//! TS source: ~/projects/rakazo/packages/adapters/src/messaging/
//! messaging-outbound-queue.ts (`sendJob`/`drainLane`/`sendRow`/
//! `sendToThread`) with job handlers from
//! runs/wakeups/background-job-handlers.ts (`messaging.send`).
//!
//! Slice scope: durable execution of recorded `messaging_outbound`
//! rows against live provider HTTP endpoints (request builders in
//! `crates/adapters/src/messaging_rest.rs`). `messaging.reply`
//! materialization (`deliverRun`: run -> outbound rows) lands with
//! worker bot-message persistence; connect-invite and file-attachment
//! rows settle as failed here rather than being sent by the generic
//! path (both need their TS-locked special flows).

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rakazo_adapters::messaging_rest::{
    linq_whatsapp_post_message, sendblue_send_group_message, sendblue_send_message,
    sendblue_transport, slack_post_message, telegram_send_message,
    whatsapp_send_text, RequestSpec, PLATFORM_DESCRIPTORS,
};
use rakazo_db::messaging_outbound::{
    lane_space_id, log_unreadable_outbound, ClaimOutcome, DM_CAP_RECHECK_MS, DM_OUTBOUND_CAP, Lane,
    MessagingOutboundRepository, OutboundRow, SEND_TIMEOUT_MS,
};
use serde_json::Value;

use crate::dispatch::{HandlerOutcome, JobHandler};
use crate::queue::WorkerQueue;
use rakazo_db::Job;

pub const MESSAGING_SEND_TASK: &str = "messaging.send";

pub type TransportFuture<'a> =
    Pin<Box<dyn std::future::Future<Output = Result<TransportResponse, String>> + Send + 'a>>;

#[derive(Debug, Clone)]
pub struct TransportResponse {
    pub status: u16,
    pub retry_after: Option<Duration>,
    pub body: Value,
}

/// Executes one provider request. Production is HTTP; tests substitute
/// a loopback/scripted transport without touching settlement logic.
pub trait MessagingTransport: Send + Sync {
    fn execute(&self, spec: &RequestSpec, timeout: Duration) -> TransportFuture<'_>;
}

pub struct HttpMessagingTransport {
    client: reqwest::Client,
}

impl HttpMessagingTransport {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
        }
    }
}

impl Default for HttpMessagingTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl MessagingTransport for HttpMessagingTransport {
    fn execute(&self, spec: &RequestSpec, timeout: Duration) -> TransportFuture<'_> {
        let client = self.client.clone();
        let spec = spec.clone();
        Box::pin(async move {
            let method = match spec.method.to_ascii_uppercase().as_str() {
                "GET" => reqwest::Method::GET,
                "PUT" => reqwest::Method::PUT,
                "PATCH" => reqwest::Method::PATCH,
                "DELETE" => reqwest::Method::DELETE,
                _ => reqwest::Method::POST,
            };
            let mut req = client.request(method, &spec.url).timeout(timeout);
            for (name, value) in &spec.headers {
                req = req.header(name.as_str(), value.as_str());
            }
            let resp = req
                .json(&spec.body)
                .send()
                .await
                .map_err(|_| "provider request failed".to_owned())?;
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after);
            let text = resp.text().await.unwrap_or_default();
            let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            Ok(TransportResponse {
                status,
                retry_after,
                body,
            })
        })
    }
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    // IMF-fixdate HTTP-date form of Retry-After.
    let when = chrono::DateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT").ok()?;
    let delta = when.with_timezone(&Utc) - Utc::now();
    delta.to_std().ok()
}

/// Where a send goes: a person's DM identity or a provider thread.
#[derive(Debug, Clone)]
pub enum SendTarget {
    Dm {
        provider: String,
        address: String,
        dm_thread_id: Option<String>,
        body: String,
        idempotency_key: String,
    },
    Thread {
        provider: String,
        thread_id: String,
        body: String,
        idempotency_key: String,
    },
}

/// Builds the live provider request for a target from process-env
/// credentials (the TS platform descriptor env contract). Missing
/// credentials are an explicit error, never a fabricated send.
pub trait ProviderCredentials: Send + Sync {
    fn spec(&self, target: &SendTarget) -> Result<RequestSpec, String>;
}

pub struct EnvProviderCredentials {
    vars: HashMap<String, String>,
}

impl EnvProviderCredentials {
    pub fn from_env() -> Self {
        let keys = [
            "SLACK_BOT_TOKEN",
            "TELEGRAM_BOT_TOKEN",
            "WHATSAPP_ACCESS_TOKEN",
            "WHATSAPP_PHONE_NUMBER_ID",
            "WHATSAPP_API_URL",
            "SENDBLUE_API_KEY_ID",
            "SENDBLUE_API_SECRET",
            "SENDBLUE_PHONE_NUMBER",
            "SENDBLUE_API_BASE_URL",
            "LINQ_WHATSAPP_API_KEY",
            "LINQ_WHATSAPP_PHONE_NUMBER",
            "LINQ_WHATSAPP_API_URL",
        ];
        let vars = keys
            .iter()
            .filter_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()).map(|v| ((*k).to_owned(), v)))
            .collect();
        Self { vars }
    }

    pub fn from_map(vars: HashMap<String, String>) -> Self {
        Self { vars }
    }

    fn get(&self, key: &str) -> Result<&str, String> {
        self.vars
            .get(key)
            .map(|v| v.as_str())
            .ok_or_else(|| format!("provider credential {key} is not configured"))
    }
}

/// `:42` / `~ns:42` id forms: the provider suffix a builder expects.
fn provider_suffix(id: &str) -> String {
    match id.split_once(':') {
        Some((_, rest)) => rest.to_owned(),
        None => id.to_owned(),
    }
}

/// TS `providerOfThreadId`.
pub fn provider_of_thread_id(thread_id: &str) -> String {
    thread_id
        .split(':')
        .next()
        .unwrap_or("")
        .split('~')
        .next()
        .unwrap_or("")
        .to_owned()
}

impl ProviderCredentials for EnvProviderCredentials {
    fn spec(&self, target: &SendTarget) -> Result<RequestSpec, String> {
        match target {
            SendTarget::Dm {
                provider,
                address,
                dm_thread_id,
                body,
                idempotency_key,
            } => match provider.as_str() {
                "slack" => {
                    let channel = dm_thread_id
                        .as_deref()
                        .map(provider_suffix)
                        .ok_or_else(|| "slack DM has no channel id".to_owned())?;
                    Ok(slack_post_message(self.get("SLACK_BOT_TOKEN")?, &channel, body, false))
                }
                "telegram" => {
                    let chat = dm_thread_id
                        .as_deref()
                        .map(provider_suffix)
                        .unwrap_or_else(|| address.clone());
                    Ok(telegram_send_message(self.get("TELEGRAM_BOT_TOKEN")?, &chat, body))
                }
                "whatsapp" => Ok(whatsapp_send_text(
                    self.get("WHATSAPP_ACCESS_TOKEN")?,
                    self.vars.get("WHATSAPP_API_URL").map(|v| v.as_str()),
                    self.get("WHATSAPP_PHONE_NUMBER_ID")?,
                    address,
                    body,
                )),
                "sendblue" => {
                    let base = self
                        .vars
                        .get("SENDBLUE_API_BASE_URL")
                        .map(|v| v.as_str())
                        .unwrap_or("https://api.sendblue.com");
                    Ok(sendblue_send_message(
                        base,
                        self.get("SENDBLUE_API_KEY_ID")?,
                        self.get("SENDBLUE_API_SECRET")?,
                        address,
                        body,
                        self.vars.get("SENDBLUE_PHONE_NUMBER").map(|v| v.as_str()),
                    ))
                }
                "linq-whatsapp" => {
                    let chat = dm_thread_id
                        .as_deref()
                        .map(provider_suffix)
                        .unwrap_or_else(|| address.clone());
                    linq_whatsapp_post_message(
                        self.vars.get("LINQ_WHATSAPP_API_URL").map(|v| v.as_str()),
                        self.get("LINQ_WHATSAPP_API_KEY")?,
                        &chat,
                        body,
                        Some(idempotency_key),
                    )
                    .map_err(|e| e.to_string())
                }
                other => Err(format!("provider {other} has no live send path")),
            },
            SendTarget::Thread {
                provider,
                thread_id,
                body,
                ..
            } => match provider.as_str() {
                "slack" => Ok(slack_post_message(
                    self.get("SLACK_BOT_TOKEN")?,
                    &provider_suffix(thread_id),
                    body,
                    false,
                )),
                "telegram" => Ok(telegram_send_message(
                    self.get("TELEGRAM_BOT_TOKEN")?,
                    &provider_suffix(thread_id),
                    body,
                )),
                "sendblue" => {
                    let base = self
                        .vars
                        .get("SENDBLUE_API_BASE_URL")
                        .map(|v| v.as_str())
                        .unwrap_or("https://api.sendblue.com");
                    let parsed = rakazo_adapters::messaging_rest::decode_sendblue_thread_id(thread_id)
                        .map_err(|e| e.to_string())?;
                    let group = parsed
                        .group_id
                        .ok_or_else(|| "sendblue thread lane is not a group".to_owned())?;
                    Ok(sendblue_send_group_message(
                        base,
                        self.get("SENDBLUE_API_KEY_ID")?,
                        self.get("SENDBLUE_API_SECRET")?,
                        &group,
                        body,
                    ))
                }
                other => Err(format!("provider {other} has no live thread send path")),
            },
        }
    }
}

/// What sending one claimed row came to (TS `SendOutcome`, minus the
/// late-settlement arm: a timed-out call is retried through the backup
/// job, and provider idempotency keys dedupe a resend).
#[derive(Debug)]
enum SendOutcome {
    Sent {
        handle: String,
        provider: Option<String>,
        transport: Option<String>,
    },
    Failed,
    Held,
    Error {
        permanent: bool,
        retry_after_ms: Option<i64>,
        message: String,
    },
}

fn transient(message: String) -> SendOutcome {
    SendOutcome::Error {
        permanent: false,
        retry_after_ms: None,
        message,
    }
}

/// Executes a built request and classifies the provider's answer:
/// HTTP acceptance (plus Slack/Telegram `ok:false` envelopes) is a
/// send; 429 and retry-after are honored; other 4xx are permanent.
async fn execute_spec(
    transport: &dyn MessagingTransport,
    spec: &RequestSpec,
) -> Result<(String, Option<String>), SendOutcome> {
    let resp = transport
        .execute(spec, Duration::from_millis(SEND_TIMEOUT_MS as u64))
        .await
        .map_err(|_| transient("provider request failed".to_owned()))?;
    let status = resp.status;
    if (200..300).contains(&status) {
        if resp.body.get("ok").and_then(Value::as_bool) == Some(false) {
            let code = resp
                .body
                .get("error")
                .and_then(Value::as_str)
                .filter(|code| {
                    code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
                .unwrap_or("provider_error")
                .to_owned();
            if code == "rate_limited" {
                return Err(SendOutcome::Error {
                    permanent: false,
                    retry_after_ms: resp.retry_after.map(|d| d.as_millis() as i64),
                    message: "provider rate limited".to_owned(),
                });
            }
            return Err(SendOutcome::Error {
                permanent: true,
                retry_after_ms: None,
                message: format!("provider refused send: {code}"),
            });
        }
        let transport_name = if spec.provider == "sendblue" {
            sendblue_transport(&resp.body).map(str::to_owned)
        } else {
            None
        };
        return Ok((
            spec.response_handle(&resp.body).unwrap_or_default(),
            transport_name,
        ));
    }
    let retry_after_ms = resp.retry_after.map(|d| d.as_millis() as i64);
    if status == 429 || status == 408 || status >= 500 {
        return Err(SendOutcome::Error {
            permanent: false,
            retry_after_ms,
            message: format!("provider transient HTTP {status}"),
        });
    }
    if (400..500).contains(&status) {
        return Err(SendOutcome::Error {
            permanent: true,
            retry_after_ms: None,
            message: format!("provider refused send: HTTP {status}"),
        });
    }
    Err(SendOutcome::Error {
        permanent: false,
        retry_after_ms,
        message: format!("provider unexpected HTTP {status}"),
    })
}

fn is_unsolicited_direct_key(key: &str) -> bool {
    key.starts_with("connect:")
        || key.starts_with("command:connected:")
        || key.starts_with("invite:")
}

fn is_connect_key(key: &str) -> bool {
    key.starts_with("connect:")
}

fn is_file_key(key: &str) -> bool {
    // TS `fileArtifactId`: `msg:<message>:file:<artifact>`.
    let parts: Vec<&str> = key.split(':').collect();
    parts.len() == 4 && parts[0] == "msg" && parts[2] == "file"
}

pub struct MessagingDelivery {
    repo: MessagingOutboundRepository,
    transport: Arc<dyn MessagingTransport>,
    creds: Arc<dyn ProviderCredentials>,
    ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
}

impl MessagingDelivery {
    pub fn new(
        repo: MessagingOutboundRepository,
        transport: Arc<dyn MessagingTransport>,
        creds: Arc<dyn ProviderCredentials>,
        ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    ) -> Self {
        Self {
            repo,
            transport,
            creds,
            ring,
        }
    }

    async fn lane_paused(&self, lane: &Lane) -> Result<bool, sqlx::Error> {
        match lane_space_id(self.repo.pool(), lane).await? {
            Some(space_id) => self.repo.space_paused(&space_id).await,
            None => Ok(false),
        }
    }

    async fn send_row(&self, row: &OutboundRow) -> SendOutcome {
        if row.kind != "dm" {
            return self.send_to_thread(row).await;
        }
        let Some(identity_id) = row.identity_id.clone() else {
            return SendOutcome::Failed;
        };
        let identity = match self.repo.load_identity(&identity_id).await {
            Ok(Some(identity)) => identity,
            Ok(None) => return SendOutcome::Failed,
            Err(_) => return transient("messaging identity load failed".to_owned()),
        };
        match self.repo.account_deactivated(&identity.user_id).await {
            Ok(true) => return SendOutcome::Failed,
            Ok(false) => {}
            Err(_) => return transient("account deactivation check failed".to_owned()),
        }
        match self.repo.space_paused(&identity.space_id).await {
            Ok(true) => return SendOutcome::Held,
            Ok(false) => {}
            Err(_) => return transient("space pause check failed".to_owned()),
        }
        let descriptor = PLATFORM_DESCRIPTORS
            .iter()
            .find(|d| d.id == identity.provider.as_str());
        if descriptor.map(|d| d.capabilities.reply_only).unwrap_or(false)
            && is_unsolicited_direct_key(&row.idempotency_key)
        {
            return SendOutcome::Failed;
        }
        if let Some(window_ms) = descriptor.and_then(|d| d.outbound.and_then(|o| o.window_ms)) {
            match identity.last_inbound_at {
                Some(last) if Utc::now() - last < chrono::Duration::milliseconds(window_ms as i64) => {}
                _ => return SendOutcome::Failed,
            }
        }
        if identity.provider == "sendblue" && identity.outbound_since_inbound >= DM_OUTBOUND_CAP {
            return SendOutcome::Held;
        }
        if is_connect_key(&row.idempotency_key) || is_file_key(&row.idempotency_key) {
            tracing::warn!(
                outbound_id = %row.id,
                "messaging delivery: connect-invite/file rows not ported yet; settling failed"
            );
            return SendOutcome::Failed;
        }
        let target = SendTarget::Dm {
            provider: identity.provider.clone(),
            address: identity.address.clone(),
            dm_thread_id: identity.dm_thread_id.clone(),
            body: row.body.clone(),
            idempotency_key: row.idempotency_key.clone(),
        };
        let spec = match self.creds.spec(&target) {
            Ok(spec) => spec,
            Err(_) => return transient("messaging provider configuration failed".to_owned()),
        };
        match execute_spec(self.transport.as_ref(), &spec).await {
            Ok((handle, transport_name)) => {
                if self.repo.count_outbound(&identity.id).await.is_err() {
                    tracing::warn!(outbound_id = %row.id, class = "database", "messaging outbound counter error");
                }
                SendOutcome::Sent {
                    handle,
                    provider: Some(identity.provider.clone()),
                    transport: transport_name,
                }
            }
            Err(outcome) => outcome,
        }
    }

    async fn send_to_thread(&self, row: &OutboundRow) -> SendOutcome {
        let Some(thread_id) = row.thread_id.clone() else {
            return SendOutcome::Failed;
        };
        if (row.kind == "group" || row.kind == "intro")
            && let Some(source_id) = &row.source_message_id
        {
            match self.repo.source_thread_user(source_id).await {
                Ok(Some(user_id)) => {
                    match self.repo.account_deactivated(&user_id).await {
                        Ok(true) => return SendOutcome::Failed,
                        Ok(false) => {}
                        Err(_) => return transient("account deactivation check failed".to_owned()),
                    }
                }
                Ok(None) => {}
                Err(_) => return transient("messaging source load failed".to_owned()),
            }
        }
        match self.lane_paused(&Lane::Thread(thread_id.clone())).await {
            Ok(true) => return SendOutcome::Held,
            Ok(false) => {}
            Err(_) => return transient("space pause check failed".to_owned()),
        }
        let provider = provider_of_thread_id(&thread_id);
        let target = SendTarget::Thread {
            provider: provider.clone(),
            thread_id: thread_id.clone(),
            body: row.body.clone(),
            idempotency_key: row.idempotency_key.clone(),
        };
        let spec = match self.creds.spec(&target) {
            Ok(spec) => spec,
            Err(_) => return transient("messaging provider configuration failed".to_owned()),
        };
        match execute_spec(self.transport.as_ref(), &spec).await {
            Ok((handle, transport_name)) => SendOutcome::Sent {
                handle,
                provider: if provider.is_empty() { None } else { Some(provider) },
                transport: transport_name,
            },
            Err(outcome) => outcome,
        }
    }

    /// F13: the Space a send job acts for (TS
    /// `holdForSpaceOf`): its row's thread or identity.
    async fn send_job_space(&self, outbound_id: &str) -> Result<Option<String>, String> {
        let row = self
            .repo
            .load_row(outbound_id)
            .await
            .map_err(|e| e.to_string())?;
        let Some(row) = row else {
            return Ok(None);
        };
        match Lane::of(&row) {
            Some(lane) => lane_space_id(self.repo.pool(), &lane)
                .await
                .map_err(|e| e.to_string()),
            None => Ok(None),
        }
    }

    /// TS `sendJob` + `drainLane`: sends one conversation's rows in
    /// order until empty, blocked, held, or retryable failure.
    /// `attempt` is this job's (number, max) when it is a backup job.
    pub async fn send_job(
        &self,
        outbound_id: &str,
        attempt: Option<(i32, i32)>,
        queue: &WorkerQueue,
    ) -> Result<HandlerOutcome, String> {
        let row = match self.repo.load_row(outbound_id).await {
            Ok(row) => row,
            Err(sqlx::Error::ColumnDecode { .. } | sqlx::Error::ColumnNotFound(_)) => {
                log_unreadable_outbound(outbound_id);
                return Ok(HandlerOutcome::Ack);
            }
            Err(_) => return Err("outbound row lookup failed".to_owned()),
        };
        let Some(row) = row else {
            return Ok(HandlerOutcome::Ack);
        };
        if !row.is_waiting() && !row.is_in_flight() {
            return Ok(HandlerOutcome::Ack);
        }
        let Some(lane) = Lane::of(&row) else {
            self.repo
                .fail_waiting(&row.id)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(HandlerOutcome::Ack);
        };
        loop {
            let claim = self
                .repo
                .claim_head(&lane, Some(outbound_id))
                .await
                .map_err(|_| "outbound claim failed".to_owned())?;
            match claim {
                ClaimOutcome::Empty => return Ok(HandlerOutcome::Ack),
                ClaimOutcome::Blocked { retry_at } => {
                    // Own backup job: move itself up (attempts reset by
                    // the replace-key enqueue, as Graphile does).
                    if let Err(e) = self.requeue(queue, outbound_id, retry_at).await {
                        tracing::warn!(error = %e, "messaging blocked requeue failed");
                    }
                    return Ok(HandlerOutcome::Ack);
                }
                ClaimOutcome::Claimed { row, claimed_at } => {
                    let own = row.id == outbound_id;
                    match self.send_row(&row).await {
                        SendOutcome::Held => {
                            self.repo
                                .release_held(&row, claimed_at)
                                .await
                                .map_err(|e| e.to_string())?;
                            if own {
                                let at = Utc::now()
                                    + chrono::Duration::milliseconds(DM_CAP_RECHECK_MS);
                                if let Err(e) = self.requeue(queue, &row.id, at).await {
                                    tracing::warn!(error = %e, "messaging held requeue failed");
                                }
                            }
                            return Ok(HandlerOutcome::Ack);
                        }
                        SendOutcome::Error {
                            permanent,
                            retry_after_ms,
                            message,
                        } => {
                            let last = own
                                && attempt
                                    .map(|(number, max)| number >= max)
                                    .unwrap_or(false);
                            if !permanent && !last {
                                self.repo
                                    .release_retry(&row, claimed_at)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                if own {
                                    return Ok(match retry_after_ms {
                                        Some(ms) => HandlerOutcome::Retry {
                                            delay_secs: ((ms + 999) / 1000).max(1),
                                        },
                                        None => return Err(message),
                                    });
                                }
                                let at = Utc::now()
                                    + chrono::Duration::milliseconds(
                                        retry_after_ms.unwrap_or(0),
                                    );
                                self.repo
                                    .enqueue_backup(&row.id, at)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                return Ok(HandlerOutcome::Ack);
                            }
                            tracing::warn!(
                                outbound_id = %row.id,
                                reason = %message,
                                "messaging outbound failed"
                            );
                            self.repo
                                .finish_failed(&row, claimed_at)
                                .await
                                .map_err(|e| e.to_string())?;
                        }
                        SendOutcome::Failed => {
                            self.repo
                                .finish_failed(&row, claimed_at)
                                .await
                                .map_err(|e| e.to_string())?;
                        }
                        SendOutcome::Sent {
                            handle,
                            provider,
                            transport,
                        } => {
                            self.repo
                                .finish_sent(
                                    &row,
                                    claimed_at,
                                    provider.as_deref(),
                                    &handle,
                                    transport.as_deref(),
                                )
                                .await
                                .map_err(|_| "outbound settlement failed".to_owned())?;
                        }
                    }
                }
            }
        }
    }

    /// Cancel-then-enqueue so the replacement backup job starts with
    /// fresh attempts (the claimed row holds the replace key until the
    /// dispatch ack deletes it; settlement tolerates the no-op ack).
    async fn requeue(
        &self,
        queue: &WorkerQueue,
        outbound_id: &str,
        at: chrono::DateTime<Utc>,
    ) -> Result<(), String> {
        queue
            .cancel(&rakazo_db::messaging_outbound::send_job_key(outbound_id))
            .await
            .map_err(|e| e.to_string())?;
        queue
            .enqueue(&Job {
                name: MESSAGING_SEND_TASK.to_owned(),
                payload: serde_json::json!({ "outboundId": outbound_id }),
                queue_name: None,
                available_at: Some(at),
                max_attempts: Some(rakazo_db::messaging_outbound::SEND_MAX_ATTEMPTS),
                replace_key: Some(rakazo_db::messaging_outbound::send_job_key(outbound_id)),
            })
            .await
            .map_err(|e| e.to_string())
    }
}

/// The `messaging.send` job handler (TS `background-job-handlers.ts`).
pub fn messaging_send_handler(delivery: Arc<MessagingDelivery>) -> JobHandler {
    Arc::new(move |ctx, job| {
        let delivery = Arc::clone(&delivery);
        Box::pin(async move {
            let outbound_id = job
                .payload
                .get("outboundId")
                .and_then(Value::as_str)
                .or_else(|| {
                    job.payload
                        .get("json")
                        .and_then(|j| j.get("outboundId"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("")
                .to_owned();
            if outbound_id.is_empty() {
                return Ok(HandlerOutcome::Ack);
            }
            // F13: while the Space is paused the job is put
            // back without using an attempt.
            let space_id = delivery.send_job_space(&outbound_id).await?;
            if let Some(delay) = rakazo_db::space_hold::paused_hold_secs(
                delivery.repo.pool(),
                space_id.as_deref(),
            )
            .await
            .map_err(|e| e.to_string())?
            {
                return Ok(HandlerOutcome::Hold { delay_secs: delay });
            }
            delivery
                .send_job(
                    &outbound_id,
                    Some((job.attempts, job.max_attempts)),
                    &ctx.queue,
                )
                .await
        })
    })
}

pub const MESSAGING_REPLY_TASK: &str = "messaging.reply";

mod mirror;

pub use mirror::{PageLinkRenderer, messaging_reply_handler, page_links_as_titles, reply_job_key};

#[cfg(test)]
mod tests;
