//! `email.lifecycle` job handler (ACC-22 W1-W7): sends a
//! scheduled lifecycle mail if it still applies, at most
//! once per person and kind. TS source:
//! `packages/adapters/src/email/lifecycle-email.ts`
//! (`createLifecycleEmailSender`).
//!
//! The handler is built and acceptance-tested but **not
//! registered** in dispatch yet: the model-credit grant is
//! BIL-2's, absent from this build, so registering would
//! consume (and drop) model-credit jobs against a stub.
//! Unregistered jobs stay queued for a capable worker.
//! BIL-2 supplies the grant implementation and the
//! registration lands with it.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use rakazo_adapters::email::lifecycle::{
    LifecycleEmailPayload, kind_str, lifecycle_job_spec, parse_payload,
};
use rakazo_adapters::product_events::ProductEvents;
use rakazo_adapters::{EmailError, SharedMailer, TransactionalEmail};
use rakazo_contracts::account::LifecycleEmailKind;
use rakazo_db::PgJobQueue;
use rakazo_db::lifecycle_mail::{recipient, wanted_agent_import, wanted_model_credit};
use rakazo_db::product_emails::{Claim, claim};
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::dispatch::{HandlerOutcome, JobHandler, err_string};

/// How far apart two product mails to one person must be
/// (W5): no person gets two of our mails closer together
/// than this, whichever kinds they are.
pub const LIFECYCLE_EMAIL_GAP: chrono::Duration = chrono::Duration::hours(24);

/// The one-time model-credit grant's answer (BIL-2
/// `ModelCreditGrant`): given now, given before, or the
/// organization is not eligible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCreditGrant {
    Granted,
    AlreadyGranted,
    Ineligible,
}

/// The credit grant seam (W4): BIL-2's `grant_model_credit`
/// implements this; tests use fakes.
pub trait GrantModelCredit: Send + Sync {
    fn grant<'a>(
        &'a self,
        organization_id: &'a str,
        owner_user_id: &'a str,
    ) -> BoxFuture<'a, Result<ModelCreditGrant, String>>;
}

/// Everything the handler needs (W1): the copy-available
/// kinds, a provider when one is configured, the queue for
/// gap moves, the grant, and optional product analytics.
pub struct LifecycleDeps {
    pub pool: PgPool,
    pub kinds: Vec<LifecycleEmailKind>,
    pub provider: Option<SharedMailer>,
    pub queue: PgJobQueue,
    pub grant: Arc<dyn GrantModelCredit>,
    pub analytics: Option<ProductEvents>,
}

/// The failure class of a send error, for logs without the
/// address (W6).
fn error_class(error: &EmailError) -> &'static str {
    match error {
        EmailError::RecipientRejected(_) => "recipient_rejected",
        EmailError::ShuttingDown(_) => "provider_shutting_down",
        EmailError::Config(_) | EmailError::BlockedInProduction(_) => "provider_configuration",
        EmailError::Transport(_) => "transport",
        EmailError::TimedOut => "provider_timeout",
        EmailError::EmulatedFailure => "emulated_failure",
    }
}

fn capture(deps: &LifecycleDeps, user_id: &str, name: &str, fields: Map<String, Value>) {
    if let Some(analytics) = &deps.analytics {
        analytics.capture(user_id, name, fields, None, &[]);
    }
}

/// The `email.lifecycle` handler (W1-W7), in TS order: kind
/// on in this worker, else stop; recipient, else stop;
/// still wanted, else stop; credit (model-credit only);
/// claim; send after the commit. Errors before the claim
/// commit retry through the queue (`Retry`); a send failure
/// after the claim is logged and never repeated.
pub fn lifecycle_mail_handler(deps: LifecycleDeps) -> JobHandler {
    let deps = Arc::new(deps);
    Arc::new(move |_ctx, job| {
        let deps = deps.clone();
        Box::pin(async move {
            let payload: LifecycleEmailPayload = match parse_payload(&job.payload) {
                Ok(payload) => payload,
                Err(error) => {
                    tracing::error!(error = %error, "lifecycle email payload rejected");
                    return Ok(HandlerOutcome::Ack);
                }
            };
            let kind = payload.kind;
            if !deps.kinds.contains(&kind) {
                return Ok(HandlerOutcome::Ack);
            }
            let Some(provider) = &deps.provider else {
                return Ok(HandlerOutcome::Ack);
            };
            let user_id = payload.user_id.as_str();
            let organization_id = payload.organization_id.as_str();
            let recipient = match recipient(&deps.pool, user_id, organization_id).await {
                Ok(recipient) => recipient,
                Err(error) => {
                    return Err(err_string(error));
                }
            };
            let Some(address) = recipient else {
                return Ok(HandlerOutcome::Ack);
            };
            let wanted = match kind {
                LifecycleEmailKind::ModelCredit => {
                    wanted_model_credit(&deps.pool, organization_id, user_id).await
                }
                LifecycleEmailKind::AgentImport => {
                    wanted_agent_import(&deps.pool, organization_id, user_id).await
                }
            };
            match wanted {
                Ok(true) => {}
                Ok(false) => return Ok(HandlerOutcome::Ack),
                Err(error) => return Err(err_string(error)),
            }
            // The mail announces the one-time credit, so it
            // goes only with it (W4). The grant is keyed to
            // the organization: a retry or a gap move gives
            // nothing twice.
            if kind == LifecycleEmailKind::ModelCredit {
                match deps.grant.grant(organization_id, user_id).await {
                    Ok(ModelCreditGrant::Granted) => {
                        capture(&deps, user_id, "model_credit_granted", Map::new());
                    }
                    Ok(ModelCreditGrant::AlreadyGranted) => {}
                    Ok(ModelCreditGrant::Ineligible) => {
                        return Ok(HandlerOutcome::Ack);
                    }
                    Err(error) => return Err(error),
                }
            }
            match claim(&deps.pool, user_id, kind_str(kind), LIFECYCLE_EMAIL_GAP).await {
                Ok(Claim::Claimed) => {}
                Ok(Claim::Skip) => return Ok(HandlerOutcome::Ack),
                Ok(Claim::NotBefore(clear_at)) => {
                    // Move the job to the gap's end under the
                    // same replace key (W5); the queue keeps
                    // the successor when this claim is acked.
                    let spec = lifecycle_job_spec(payload.clone(), clear_at);
                    let job = rakazo_db::Job {
                        name: rakazo_adapters::email::lifecycle::LIFECYCLE_JOB_NAME.to_string(),
                        payload: serde_json::to_value(&spec.payload).map_err(err_string)?,
                        queue_name: Some(spec.queue_name),
                        available_at: Some(spec.available_at),
                        max_attempts: Some(spec.max_attempts),
                        replace_key: Some(spec.replace_key),
                    };
                    deps.queue
                        .enqueue_after_claim(&job)
                        .await
                        .map_err(err_string)?;
                    return Ok(HandlerOutcome::Ack);
                }
                Err(error) => return Err(err_string(error)),
            }
            // Claimed before sending: a delivery that may
            // have gone out is never repeated (W6).
            let message = TransactionalEmail {
                to: vec![address],
                from: None,
                cc: Vec::new(),
                reply_to: None,
                subject: payload.message.subject.clone(),
                text: payload.message.text.clone(),
                html: payload.message.html.clone(),
                headers: payload.message.headers.clone(),
            };
            if let Err(error) = provider.send(message).await {
                tracing::error!(
                    class = error_class(&error),
                    email_kind = kind_str(kind),
                    "lifecycle email delivery failed"
                );
                return Ok(HandlerOutcome::Ack);
            }
            let mut fields = Map::new();
            fields.insert(
                "email".to_string(),
                Value::String(kind_str(kind).to_string()),
            );
            capture(&deps, user_id, "lifecycle_email_sent", fields);
            Ok(HandlerOutcome::Ack)
        })
    })
}
