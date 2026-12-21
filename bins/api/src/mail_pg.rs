//! Postgres-backed `mail.*` procedures (MSG-18): the
//! mailbox, threads, thread and state procedures plus
//! send over `BotMailRepository` (the shared send core
//! with reserve, transport and limits). The lab gate
//! (person or deployment `mail`) and the TS error
//! texts come from `apps/api/src/routes/mail.ts`.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use axum::routing::post;
use axum::{Extension, Json, Router};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::artifacts::{
    GetMailThreadInput, ListMailThreadsInput, MailMailbox, MailProviderKind, MailThreadDetail,
    SendMailInput, SetMailThreadStateInput,
};
use rakazo_db::bot_mail::{BotMailRepository, mailbox_address, thread_labels, to_mail_message};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::rpc::RpcError;
use axum::middleware;

fn not_found(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.into(),
        status: 404,
    }
}

fn storage(error: rakazo_db::error::DbError) -> RpcError {
    tracing::warn!(error = %error, "mail storage failed");
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Internal error".to_owned(),
        status: 500,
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

/// Deployment labs from the environment (TS
/// `deploymentLabsFromEnv`): only `board` has a knob.
fn deployment_labs_from_env() -> Vec<String> {
    if std::env::var("TICKET_BOARD_ENABLED").ok().as_deref() == Some("true") {
        vec!["board".to_owned()]
    } else {
        Vec::new()
    }
}

/// Postgres-backed mail store.
#[derive(Clone)]
pub struct PgMailStore {
    repo: Arc<BotMailRepository>,
    deployment_labs: Vec<String>,
    inbound_domain: Option<String>,
    email_provider: Option<rakazo_adapters::mailer::SharedMailer>,
}

impl PgMailStore {
    pub fn new(pool: PgPool) -> Self {
        let domain = rakazo_db::bot_mail_send::inbound_domain();
        let provider = std::env::var("BOT_EMAIL_SMTP_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .and_then(|url| {
                rakazo_adapters::mailer::configured_bot_email_provider(
                    Some(&url),
                    domain.as_deref(),
                )
                .ok()
                .flatten()
            });
        Self::with_parts(
            BotMailRepository::with_keyring(pool, ContentKeyRing::from_process_env().map(Arc::new)),
            deployment_labs_from_env(),
            domain,
        )
        .with_email_provider(provider)
    }

    pub fn with_parts(
        repo: BotMailRepository,
        deployment_labs: Vec<String>,
        inbound_domain: Option<String>,
    ) -> Self {
        Self {
            repo: Arc::new(repo),
            deployment_labs,
            inbound_domain,
            email_provider: None,
        }
    }

    /// Attach the delivery provider (tests inject a local one).
    pub fn with_email_provider(
        mut self,
        provider: Option<rakazo_adapters::mailer::SharedMailer>,
    ) -> Self {
        self.email_provider = provider;
        self
    }

    /// Override the deployment labs (tests observe the
    /// deployment-wide gate TS injects through deps).
    pub fn with_deployment_labs(mut self, labs: Vec<String>) -> Self {
        self.deployment_labs = labs;
        self
    }

    fn lab_allowed(&self, actor: &ActorContext) -> bool {
        self.deployment_labs.iter().any(|lab| lab == "mail")
            || actor.user_labs.iter().any(|lab| lab == "mail")
    }

    pub async fn dispatch_as(
        &self,
        actor: &ActorContext,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        if domain != "mail" {
            return Err(RpcError::not_found(&format!("{domain}/{procedure}")));
        }
        if !self.lab_allowed(actor) {
            return Err(RpcError::forbidden("Mail is not enabled for this account"));
        }
        match procedure {
            "mailboxes" => self.mailboxes(actor).await,
            "threads" => self.threads(actor, input).await,
            "thread" => self.thread(actor, input).await,
            "setThreadState" => self.set_thread_state(actor, input).await,
            "send" => self.send(actor, input).await,
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }

    async fn mailboxes(&self, actor: &ActorContext) -> Result<Value, RpcError> {
        let rows = self
            .repo
            .mailboxes(actor.actor.space_id.as_str(), actor.actor.user_id.as_str())
            .await
            .map_err(storage)?;
        let out: Vec<MailMailbox> = rows
            .into_iter()
            .map(|row| {
                let domain = self.inbound_domain.as_deref();
                MailMailbox {
                    id: sid(&row.bot.id),
                    provider: MailProviderKind::Bot,
                    address: mailbox_address(
                        row.bot.address_name.as_deref().unwrap_or_default(),
                        domain,
                    ),
                    display_name: row.bot.name.clone(),
                    bot_id: Some(sid(&row.bot.id)),
                    bot_color: row.bot.color.clone(),
                    bot_avatar_set: row.bot.avatar_set.clone(),
                    unread_count: row.unread_count,
                }
            })
            .collect();
        Ok(json!(out))
    }

    async fn threads(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: ListMailThreadsInput =
            serde_json::from_value(input.clone()).map_err(|_| RpcError::validation_failed())?;
        if let Some(limit) = parsed.limit
            && !(1..=100).contains(&limit)
        {
            return Err(RpcError::bad_request(
                "mail/threads input is invalid: limit must be between 1 and 100",
            ));
        }
        let limit = parsed
            .limit
            .unwrap_or(rakazo_db::bot_mail::DEFAULT_THREAD_LIMIT);
        let bot_ids = match &parsed.mailbox_id {
            Some(mailbox_id) => {
                let bot = self.require_owned_bot(actor, mailbox_id.as_str()).await?;
                vec![bot.id]
            }
            None => self
                .repo
                .mailboxes(actor.actor.space_id.as_str(), actor.actor.user_id.as_str())
                .await
                .map_err(storage)?
                .into_iter()
                .map(|row| row.bot.id)
                .collect(),
        };
        let summaries = self
            .repo
            .list_threads(
                actor.actor.space_id.as_str(),
                &bot_ids,
                parsed.folder,
                parsed.label_id.as_ref().map(|id| id.as_str()),
                parsed.search.as_deref(),
                limit,
            )
            .await
            .map_err(storage)?;
        Ok(json!({ "threads": summaries }))
    }

    async fn thread(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: GetMailThreadInput =
            serde_json::from_value(input.clone()).map_err(|_| RpcError::validation_failed())?;
        let bot = self
            .require_owned_bot(actor, parsed.mailbox_id.as_str())
            .await?;
        let messages = self
            .repo
            .thread_messages(
                actor.actor.space_id.as_str(),
                &bot.id,
                parsed.thread_id.as_str(),
            )
            .await
            .map_err(storage)?;
        if messages.is_empty() {
            return Err(not_found("Thread not found"));
        }
        let mut label_ids: Vec<String> = Vec::new();
        for message in &messages {
            for label in &message.label_ids {
                if !label_ids.contains(label) {
                    label_ids.push(label.clone());
                }
            }
        }
        let labels = thread_labels(self.repo.pool(), actor.actor.space_id.as_str(), &label_ids)
            .await
            .map_err(storage)?;
        let subject = messages
            .first()
            .map(|m| m.subject.clone())
            .unwrap_or_default();
        let detail = MailThreadDetail {
            id: sid(parsed.thread_id.as_str()),
            mailbox_id: sid(&bot.id),
            subject,
            messages: messages.iter().map(to_mail_message).collect(),
            labels,
        };
        Ok(serde_json::to_value(detail).unwrap_or(Value::Null))
    }

    async fn set_thread_state(
        &self,
        actor: &ActorContext,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: SetMailThreadStateInput =
            serde_json::from_value(input.clone()).map_err(|_| RpcError::validation_failed())?;
        if parsed.read.is_none() && parsed.archived.is_none() {
            return Err(RpcError::bad_request(
                "mail/setThreadState input is invalid: Specify read or archived",
            ));
        }
        let bot = self
            .require_owned_bot(actor, parsed.mailbox_id.as_str())
            .await?;
        let (updated, found) = self
            .repo
            .set_thread_state(
                actor.actor.space_id.as_str(),
                &bot.id,
                parsed.thread_id.as_str(),
                parsed.read,
                parsed.archived,
                parsed.through_message_id.as_ref().map(|id| id.as_str()),
            )
            .await
            .map_err(storage)?;
        if !found {
            return Err(not_found("Message not found in thread"));
        }
        rakazo_db::space_changes::publish(
            self.repo.pool(),
            actor.actor.space_id.as_str(),
            rakazo_contracts::spaces::SpaceChangeKind::Mail,
        )
        .await;
        Ok(json!({ "threadId": parsed.thread_id, "updated": updated }))
    }

    async fn require_owned_bot(
        &self,
        actor: &ActorContext,
        bot_id: &str,
    ) -> Result<rakazo_db::bot_mail::OwnedBot, RpcError> {
        self.repo
            .require_owned_bot(
                actor.actor.space_id.as_str(),
                actor.actor.user_id.as_str(),
                bot_id,
            )
            .await
            .map_err(storage)?
            .ok_or_else(|| not_found("Mailbox not found"))
    }
}

fn sid(value: &str) -> rakazo_contracts::ids::Id {
    rakazo_contracts::ids::Id::new(value.to_owned())
        .unwrap_or_else(|_| rakazo_contracts::ids::Id::new("x").expect("static id"))
}

impl PgMailStore {
    /// Send through the shared core (TS
    /// `sendBotEmailCore`): checks, allowance reserve,
    /// sealed record, transport, publish.
    async fn send(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: SendMailInput =
            serde_json::from_value(input.clone()).map_err(|_| RpcError::validation_failed())?;
        let bot = self
            .require_owned_bot(actor, parsed.mailbox_id.as_str())
            .await?;
        let send_input = rakazo_db::bot_mail_send::SendBotEmailInput {
            space_id: actor.actor.space_id.as_str().to_owned(),
            user_id: actor.actor.user_id.as_str().to_owned(),
            bot_id: bot.id.clone(),
            bot_space_id: actor.actor.space_id.as_str().to_owned(),
            bot_user_id: actor.actor.user_id.as_str().to_owned(),
            bot_name: bot.name.clone(),
            to: parsed
                .to
                .iter()
                .map(|a| {
                    rakazo_contracts::bots_email::normalize_bot_email_recipient(a)
                        .unwrap_or_else(|| a.clone())
                })
                .collect(),
            cc: parsed
                .cc
                .clone()
                .unwrap_or_default()
                .iter()
                .map(|a| {
                    rakazo_contracts::bots_email::normalize_bot_email_recipient(a)
                        .unwrap_or_else(|| a.clone())
                })
                .collect(),
            subject: parsed
                .subject
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            text: parsed.text.trim().to_owned(),
            in_reply_to_message_id: parsed
                .in_reply_to_message_id
                .as_ref()
                .map(|id| id.as_str().to_owned()),
            idempotency_key: None,
            secrets: Vec::new(),
        };
        let outcome = self
            .repo
            .send_bot_email(
                self.email_provider.as_ref(),
                self.inbound_domain.as_deref(),
                &send_input,
            )
            .await
            .map_err(storage)?;
        let sent = match outcome {
            Ok(sent) => sent,
            Err(refusal) => {
                return Err(match refusal.code {
                    "forbidden" => RpcError {
                        code: "FORBIDDEN",
                        message: refusal.message,
                        status: 403,
                    },
                    "no_address" | "reply_not_found" => not_found(refusal.message),
                    "interrupted" => RpcError {
                        code: "CONFLICT",
                        message: refusal.message,
                        status: 409,
                    },
                    "send_failed" => RpcError {
                        code: "INTERNAL_SERVER_ERROR",
                        message: refusal.message,
                        status: 500,
                    },
                    _ => RpcError::bad_request(refusal.message),
                });
            }
        };
        rakazo_db::space_changes::publish(
            self.repo.pool(),
            actor.actor.space_id.as_str(),
            rakazo_contracts::spaces::SpaceChangeKind::Mail,
        )
        .await;
        Ok(json!({
            "id": sent.id,
            "threadId": sent.thread_id,
            "messageId": sent.message_id,
            "from": sent.from,
            "to": sent.to,
            "cc": sent.cc,
        }))
    }
}

fn mail_procedure_route(procedure: &'static str) -> MethodRouter<Arc<PgMailStore>> {
    post(
        move |State(store): State<Arc<PgMailStore>>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            let Some(Extension(actor)) = actor else {
                return error_response(RpcError::unauthorized());
            };
            let input: Value = if body.is_empty() {
                Value::Null
            } else {
                match serde_json::from_slice::<Value>(&body) {
                    Ok(value) => value.get("json").cloned().unwrap_or(value),
                    Err(err) => {
                        return error_response(RpcError::bad_request(format!(
                            "Request body is not valid JSON: {err}"
                        )));
                    }
                }
            };
            match store.dispatch_as(&actor, "mail", procedure, &input).await {
                Ok(output) => Json(json!({ "json": output })).into_response(),
                Err(err) => error_response(err),
            }
        },
    )
}

/// Builds the Postgres-backed `mail.*` router.
pub fn router_with_guard(pool: PgPool, guard: Option<SignedInGuard>) -> Router {
    router_with_store(Arc::new(PgMailStore::new(pool)), guard)
}

/// Router over a caller-supplied store (tests).
pub fn router_with_store(store: Arc<PgMailStore>, guard: Option<SignedInGuard>) -> Router {
    let mut router = Router::new();
    for procedure in ["mailboxes", "threads", "thread", "setThreadState", "send"] {
        let path = format!("/rpc/mail/{procedure}");
        router = router.route(&path, mail_procedure_route(procedure));
    }
    let router = router.with_state(store);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}
