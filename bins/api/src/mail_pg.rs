//! Postgres-backed `mail.*` procedures (MSG-18): the
//! mailbox, threads, thread and state procedures plus
//! send-as-record over `BotMailRepository`. The lab
//! gate (person or deployment `mail`) and the TS error
//! texts come from `apps/api/src/routes/mail.ts`.
//! Transport delivery and the daily send limits are
//! MSG-19: send here records the row only.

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
use rakazo_db::bot_mail::{
    BotMailRepository, mailbox_address, new_row_id, thread_labels, to_mail_message,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::rpc::RpcError;
use axum::middleware;

const MAX_REFERENCES: usize = 20;
const RECIPIENTS_MAX: usize = 10;
const TEXT_MAX_CHARS: usize = 20_000;
const SUBJECT_MAX_CHARS: usize = 500;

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

/// The inbound domain (TS `inboundEmailFromEnv`).
fn inbound_domain() -> Option<String> {
    std::env::var("INBOUND_EMAIL_DOMAIN")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("RAKAZO_INBOUND_EMAIL_DOMAIN")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .map(|value| value.trim().to_lowercase())
}

/// Postgres-backed mail store.
#[derive(Clone)]
pub struct PgMailStore {
    repo: Arc<BotMailRepository>,
    deployment_labs: Vec<String>,
    inbound_domain: Option<String>,
}

impl PgMailStore {
    pub fn new(pool: PgPool) -> Self {
        Self::with_parts(
            BotMailRepository::with_keyring(pool, ContentKeyRing::from_process_env().map(Arc::new)),
            deployment_labs_from_env(),
            inbound_domain(),
        )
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
        }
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

/// One recipient, domain lowercased (TS
/// `BotEmailRecipientSchema`); `None` when not an
/// email address.
fn normalize_recipient(address: &str) -> Option<String> {
    let at = address.rfind('@')?;
    let (local, domain) = address.split_at(at);
    let domain = &domain[1..];
    if local.is_empty()
        || local.len() > 64
        || domain.is_empty()
        || domain.len() > 255
        || address.contains(char::is_whitespace)
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return None;
    }
    Some(format!("{local}@{}", domain.to_lowercase()))
}

impl PgMailStore {
    /// Send as record (TS `sendBotEmailCore` minus the
    /// transport and, until MSG-19, the allowance
    /// reserve): validate, derive the subject and
    /// threading, record the sealed row, publish.
    async fn send(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: SendMailInput =
            serde_json::from_value(input.clone()).map_err(|_| RpcError::validation_failed())?;
        let bot = self
            .require_owned_bot(actor, parsed.mailbox_id.as_str())
            .await?;
        let Some(domain) = self.inbound_domain.as_deref() else {
            return Err(RpcError::bad_request("This server can't send email."));
        };
        let cc_input = parsed.cc.clone().unwrap_or_default();
        if parsed.to.is_empty() {
            return Err(RpcError::bad_request("Name at least one recipient."));
        }
        if parsed.to.len() + cc_input.len() > RECIPIENTS_MAX {
            return Err(RpcError::bad_request("Send to at most 10 people at once."));
        }
        let mut to = Vec::with_capacity(parsed.to.len());
        for address in &parsed.to {
            match normalize_recipient(address) {
                Some(normalized) => to.push(normalized),
                None => {
                    return Err(RpcError::bad_request(format!(
                        "Invalid recipient: {address}"
                    )));
                }
            }
        }
        let mut cc = Vec::with_capacity(cc_input.len());
        for address in &cc_input {
            match normalize_recipient(address) {
                Some(normalized) => cc.push(normalized),
                None => {
                    return Err(RpcError::bad_request(format!(
                        "Invalid recipient: {address}"
                    )));
                }
            }
        }
        let text = parsed.text.trim();
        if text.is_empty() || text.encode_utf16().count() > TEXT_MAX_CHARS {
            return Err(RpcError::bad_request(
                "The email body is empty or exceeds the maximum length.",
            ));
        }
        let Some(address_name) = bot.address_name.as_deref() else {
            return Err(not_found("You don't have an email address yet."));
        };
        let from_address = format!("{address_name}@{domain}");
        let original = match &parsed.in_reply_to_message_id {
            Some(message_id) => Some(
                self.repo
                    .message_for_reply(actor.actor.space_id.as_str(), &bot.id, message_id.as_str())
                    .await
                    .map_err(storage)?
                    .ok_or_else(|| not_found("No email with that id in your inbox."))?,
            ),
            None => None,
        };
        let raw_subject = match parsed.subject.as_deref().map(str::trim) {
            Some(subject) if !subject.is_empty() => subject.to_owned(),
            _ => match &original {
                Some(original) if original.subject.to_lowercase().starts_with("re:") => {
                    original.subject.clone()
                }
                Some(original) => format!("Re: {}", original.subject),
                None => String::new(),
            },
        };
        let collapsed: String = raw_subject
            .chars()
            .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
            .collect();
        let subject: String = collapsed.chars().take(SUBJECT_MAX_CHARS).collect();
        if subject.is_empty() {
            return Err(RpcError::bad_request("Give the email a subject."));
        }
        let references: Vec<String> = match &original {
            Some(original) => {
                let mut refs = original.references.clone().unwrap_or_default();
                if let Some(message_id) = &original.message_id {
                    refs.push(message_id.clone());
                }
                refs.iter()
                    .skip(refs.len().saturating_sub(MAX_REFERENCES))
                    .cloned()
                    .collect()
            }
            None => Vec::new(),
        };
        let row_id = new_row_id();
        let clean_domain = domain.trim().to_lowercase();
        let message_id = format!("<{row_id}@{clean_domain}>");
        let thread_id: Option<String> = original.as_ref().map(|original| {
            original
                .thread_id
                .clone()
                .unwrap_or_else(|| original.id.clone())
        });
        let key = format!("sent:mail:{row_id}");
        self.repo
            .record_sent(
                &row_id,
                actor.actor.space_id.as_str(),
                &bot.id,
                &from_address,
                &bot.name,
                &to,
                &cc,
                &subject,
                text,
                thread_id.as_deref(),
                &message_id,
                &references,
                &key,
            )
            .await
            .map_err(storage)?;
        rakazo_db::space_changes::publish(
            self.repo.pool(),
            actor.actor.space_id.as_str(),
            rakazo_contracts::spaces::SpaceChangeKind::Mail,
        )
        .await;
        let effective_thread = thread_id.unwrap_or_else(|| row_id.clone());
        Ok(json!({
            "id": row_id,
            "threadId": effective_thread,
            "messageId": message_id,
            "from": from_address,
            "to": to,
            "cc": cc,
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
