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

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rakazo_adapters::messaging_rest::{
    linq_whatsapp_post_message, sendblue_send_group_message, sendblue_send_message,
    sendblue_transport, slack_post_message, split_outbound_body, telegram_send_message,
    whatsapp_send_text, RequestSpec, PLATFORM_DESCRIPTORS,
};
use rakazo_db::messaging_outbound::{
    lane_space_id, ClaimOutcome, NewOutboundRow, DM_CAP_RECHECK_MS, DM_OUTBOUND_CAP, Lane,
    MessagingOutboundRepository, OutboundRow, SEND_TIMEOUT_MS,
};
use sqlx::Row as _;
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
                .map_err(|e| format!("provider request failed: {e}"))?;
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
        .map_err(transient)?;
    let status = resp.status;
    if (200..300).contains(&status) {
        if resp.body.get("ok").and_then(Value::as_bool) == Some(false) {
            let code = resp
                .body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("provider_error")
                .to_owned();
            if code == "rate_limited" {
                return Err(SendOutcome::Error {
                    permanent: false,
                    retry_after_ms: resp.retry_after.map(|d| d.as_millis() as i64),
                    message: format!("provider rate limited: {code}"),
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

    async fn lane_paused(&self, lane: &Lane) -> bool {
        match lane_space_id(self.repo.pool(), lane).await {
            Ok(Some(space_id)) => self.repo.space_paused(&space_id).await.unwrap_or(false),
            _ => false,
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
            Err(e) => return transient(format!("identity load failed: {e}")),
        };
        match self.repo.account_deactivated(&identity.user_id).await {
            Ok(true) => return SendOutcome::Failed,
            Ok(false) => {}
            Err(e) => return transient(format!("deactivation check failed: {e}")),
        }
        if self.repo.space_paused(&identity.space_id).await.unwrap_or(false) {
            return SendOutcome::Held;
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
                key = %row.idempotency_key,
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
            Err(e) => return transient(e),
        };
        match execute_spec(self.transport.as_ref(), &spec).await {
            Ok((handle, transport_name)) => {
                if let Err(e) = self.repo.count_outbound(&identity.id).await {
                    tracing::warn!(error = %e, "messaging outbound counter error");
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
                    if self.repo.account_deactivated(&user_id).await.unwrap_or(false) {
                        return SendOutcome::Failed;
                    }
                }
                Ok(None) => {}
                Err(e) => return transient(format!("source load failed: {e}")),
            }
        }
        if self.lane_paused(&Lane::Thread(thread_id.clone())).await {
            return SendOutcome::Held;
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
            Err(e) => return transient(e),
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

    /// TS `sendJob` + `drainLane`: sends one conversation's rows in
    /// order until empty, blocked, held, or retryable failure.
    /// `attempt` is this job's (number, max) when it is a backup job.
    pub async fn send_job(
        &self,
        outbound_id: &str,
        attempt: Option<(i32, i32)>,
        queue: &WorkerQueue,
    ) -> Result<HandlerOutcome, String> {
        let row = self
            .repo
            .load_row(outbound_id)
            .await
            .map_err(|e| e.to_string())?;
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
                .map_err(|e| e.to_string())?;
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
                                .map_err(|e| e.to_string())?;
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

/// TS `messagingReplyJobKey`.
pub fn reply_job_key(run_id: &str) -> String {
    format!("messaging.reply:{run_id}")
}

// ---------------------------------------------------------------------------
// deliverRun materialization (TS messaging-delivery.ts `deliverRun` /
// `recordDirectRun`, terminal 1:1 path). Channel/team-chat/delegated
// lanes and file attachments remain deferred; a channel source stays
// in the app instead of posting to a direct chat (TS keeps it too).
// ---------------------------------------------------------------------------

fn code_skip_ranges(text: &str) -> Vec<(usize, usize)> {
    // Fenced blocks (``` toggle lines) and inline code spans are left
    // as written by the TS converter; approximate with fence toggles
    // plus same-line backtick pairs.
    let mut ranges = Vec::new();
    let mut fence_start: Option<usize> = None;
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            match fence_start {
                None => fence_start = Some(offset),
                Some(start) => {
                    ranges.push((start, offset + line.len()));
                    fence_start = None;
                }
            }
        }
        offset += line.len();
    }
    if let Some(start) = fence_start {
        ranges.push((start, text.len()));
    }
    // Inline spans outside fences: pair backticks per line.
    let mut in_fence = false;
    let mut line_offset = 0usize;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            line_offset += line.len();
            continue;
        }
        if !in_fence {
            let bytes = line.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'`'
                    && let Some(close) = line[i + 1..].find('`')
                {
                    ranges.push((line_offset + i, line_offset + i + 1 + close + 1));
                    i += close + 2;
                    continue;
                }
                i += 1;
            }
        }
        line_offset += line.len();
    }
    ranges
}

fn in_ranges(ranges: &[(usize, usize)], at: usize) -> bool {
    ranges.iter().any(|(s, e)| at >= *s && at < *e)
}

/// TS `pageLinksAsTitles`: `[title](page:<id>)` becomes the title (or
/// the linker's rendering), outside code spans/fences and escapes.
/// Renders a page link `(title, page_id)` for outbound text.
pub type PageLinkRenderer<'a> = &'a dyn Fn(&str, &str) -> String;

pub fn page_links_as_titles(
    text: &str,
    link: Option<PageLinkRenderer<'_>>,
) -> String {
    let skips = if text.contains('`') {
        code_skip_ranges(text)
    } else {
        Vec::new()
    };
    let bytes: Vec<char> = text.chars().collect();
    let byte_at: Vec<usize> = {
        let mut v = Vec::with_capacity(bytes.len() + 1);
        let mut acc = 0;
        for c in &bytes {
            v.push(acc);
            acc += c.len_utf8();
        }
        v.push(acc);
        v
    };
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = bytes[i];
        if ch == '\\' {
            if i + 1 < bytes.len() {
                out.push(ch);
                out.push(bytes[i + 1]);
                i += 2;
            } else {
                out.push(ch);
                i += 1;
            }
            continue;
        }
        if ch == '[' && !in_ranges(&skips, byte_at[i]) {
            // Parse a title up to ']' (no unescaped '[' or newline).
            let mut title = String::new();
            let mut j = i + 1;
            let mut closed = false;
            while j < bytes.len() {
                let next = bytes[j];
                if next == '\\' && j + 1 < bytes.len() && "\\`*_{}()#+-.!|".contains(bytes[j + 1]) {
                    title.push(bytes[j + 1]);
                    j += 2;
                } else if next == ']' {
                    closed = true;
                    break;
                } else if next == '[' || next == '\n' {
                    break;
                } else {
                    title.push(next);
                    j += 1;
                }
            }
            if closed {
                let rest: String = bytes[j + 1..].iter().collect();
                if let Some(after) = rest.strip_prefix("(page:") {
                    let id_end = after
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                        .unwrap_or(after.len());
                    let id = &after[..id_end];
                    if !id.is_empty()
                        && id.len() <= 64
                        && after[id_end..].starts_with(')')
                    {
                        match link {
                            Some(render) => out.push_str(&render(&title, id)),
                            None => out.push_str(&title),
                        }
                        i = j + 1 + 6 + id.len() + 1;
                        continue;
                    }
                }
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn strip_directional_controls(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            !matches!(*c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

fn flat_product_text(value: Option<&str>) -> Option<String> {
    let flat = value.map(|v| {
        strip_directional_controls(v)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    })?;
    if flat.is_empty() { None } else { Some(flat) }
}

/// TS `productTextLines` over a raw blocks value.
fn product_text_lines(block: &Value) -> Vec<String> {
    let Some(items) = block.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for item in items {
        let Some(title) = flat_product_text(item.get("title").and_then(Value::as_str)) else {
            continue;
        };
        let variant = flat_product_text(item.get("variant").and_then(Value::as_str));
        let price = flat_product_text(item.get("price").and_then(Value::as_str));
        let out_of_stock = item.get("inStock").and_then(Value::as_bool) == Some(false);
        let details: Vec<&str> = [
            price.as_deref().unwrap_or(""),
            if out_of_stock { "out of stock" } else { "" },
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
        let store = flat_product_text(item.get("store").and_then(Value::as_str));
        let href = flat_product_text(item.get("href").and_then(Value::as_str));
        let mut line = title;
        if let Some(variant) = variant {
            line.push_str(&format!(" ({variant})"));
        }
        if !details.is_empty() {
            line.push_str(&format!(": {}", details.join(", ")));
        }
        if let Some(store) = store {
            line.push_str(&format!(" ({store})"));
        }
        if let Some(href) = href {
            line.push_str(&format!(" ({href})"));
        }
        lines.push(line);
    }
    lines
}

/// Pages the run's replies already link by name (TS `linkedPageIds`).
fn linked_page_ids(blocks_per_message: &[Value]) -> std::collections::HashSet<String> {
    let mut ids = std::collections::HashSet::new();
    for blocks in blocks_per_message {
        let Some(blocks) = blocks.as_array() else { continue };
        for block in blocks {
            if block.get("kind").and_then(Value::as_str) != Some("text") {
                continue;
            }
            let Some(text) = block.get("text").and_then(Value::as_str) else {
                continue;
            };
            let converted = page_links_as_titles(text, None);
            let mut rest = text;
            while let Some(start) = rest.find("](page:") {
                let after = &rest[start + 8..];
                let id_end = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                    .unwrap_or(after.len());
                let id = &after[..id_end];
                if !id.is_empty() && id.len() <= 64 && after[id_end..].starts_with(')') {
                    let link_text = &rest[start..start + 8 + id_end + 1];
                    let before = text.matches(link_text).count();
                    let after_count = converted.matches(link_text).count();
                    if after_count < before {
                        ids.insert(id.to_owned());
                    }
                }
                rest = &after[id_end..];
            }
        }
    }
    ids
}

/// TS `extractText` for the terminal 1:1 path (asks off): text with
/// page links titled, products as lines, app cards as one line, page
/// blocks as their link/title when not already linked.
fn extract_outbound_text(
    blocks: &Value,
    linked_pages: &std::collections::HashSet<String>,
    page_link: Option<PageLinkRenderer<'_>>,
    app_url: Option<&str>,
) -> String {
    let Some(blocks) = blocks.as_array() else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        match block.get("kind").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    parts.push(page_links_as_titles(text, page_link));
                }
            }
            Some("products") => parts.extend(product_text_lines(block)),
            Some("app") => {
                parts.push(match app_url {
                    Some(url) => format!("A connected app sent a card. Open it in the app: {url}"),
                    None => "A connected app sent a card. (Open it in the app.)".to_owned(),
                });
            }
            Some("page") => {
                let title = block.get("title").and_then(Value::as_str);
                let page_id = block.get("pageId").and_then(Value::as_str);
                if let (Some(title), Some(page_id)) = (title, page_id)
                    && !linked_pages.contains(page_id)
                {
                    parts.push(match page_link {
                        Some(render) => render(title, page_id),
                        None => title.to_owned(),
                    });
                }
            }
            _ => {}
        }
    }
    parts.join("\n").trim().to_owned()
}

fn count_artifact_refs(blocks: &Value) -> usize {
    let Some(blocks) = blocks.as_array() else {
        return 0;
    };
    blocks
        .iter()
        .filter(|b| {
            matches!(
                b.get("kind").and_then(Value::as_str),
                Some("image") | Some("file") | Some("attachment")
            )
        })
        .count()
}

fn random_outbound_id() -> String {
    let mut bytes = [0u8; 12];
    if getrandom::fill(&mut bytes).is_ok() {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        return format!("out_{hex}");
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("out_fallback{nanos:x}")
}

fn encode_uri_component(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl MessagingDelivery {
    /// Opens a stored blocks column; `None` when sealed content cannot
    /// be opened (TS `intact: false` read — the lane stays in-app).
    fn open_blocks(
        &self,
        space_id: &str,
        thread_id: &str,
        message_id: &str,
        text: &str,
    ) -> Option<Value> {
        let value: Value = serde_json::from_str(text).ok()?;
        let Some(ring) = &self.ring else {
            return Some(value);
        };
        let location = rakazo_auth::content_crypto::ContentLocation {
            table: "messages".to_string(),
            column: "blocks".to_string(),
            row_id: message_id.to_owned(),
            owner: thread_id.to_owned(),
        };
        rakazo_auth::content_rows::open_json_located(ring, &location, space_id, &value).ok()
    }

    /// TS `deliverRun` (terminal 1:1 path): records the run's bot
    /// messages into the linked DM lane (one row per platform part),
    /// stamps the run mirrored, and drains the lane now. Missing
    /// identity/source, channel sources, and non-terminal runs stay
    /// in the app (Ack, nothing recorded).
    pub async fn deliver_run(
        &self,
        run_id: &str,
        queue: &WorkerQueue,
    ) -> Result<HandlerOutcome, String> {
        let pool = self.repo.pool().clone();
        let run_row = sqlx::query(
            "SELECT bot_id, thread_id, status FROM public.rakazo_runs WHERE run_id = $1",
        )
        .bind(run_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some(run_row) = run_row else {
            return Ok(HandlerOutcome::Ack);
        };
        let bot_id: String = run_row.try_get("bot_id").map_err(|e| e.to_string())?;
        let thread_id: String = run_row.try_get("thread_id").map_err(|e| e.to_string())?;
        let status: String = run_row.try_get("status").map_err(|e| e.to_string())?;
        if !matches!(status.as_str(), "completed" | "failed" | "cancelled") {
            // Non-terminal asks/progress delivery is deferred; the
            // terminal reply job covers the ended run.
            return Ok(HandlerOutcome::Ack);
        }
        let thread_row = sqlx::query(
            r#"SELECT "spaceId", "userId", "memberUserId" FROM "threads" WHERE "id" = $1"#,
        )
        .bind(&thread_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some(thread_row) = thread_row else {
            return Ok(HandlerOutcome::Ack);
        };
        let space_id: String = thread_row.try_get("spaceId").map_err(|e| e.to_string())?;
        let thread_user: String = thread_row.try_get("userId").map_err(|e| e.to_string())?;
        let member_user: Option<String> = thread_row.try_get("memberUserId").map_err(|e| e.to_string())?;

        let conversation_mode: Option<String> = sqlx::query_scalar(
            r#"SELECT "conversationMode" FROM "bots" WHERE "id" = $1"#,
        )
        .bind(&bot_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| e.to_string())?;
        let is_private = conversation_mode.as_deref() == Some("private");
        if member_user.is_none() && is_private {
            return Ok(HandlerOutcome::Ack);
        }
        let target_user = member_user.as_deref().unwrap_or(thread_user.as_str());
        let Some(identity) = self
            .repo
            .load_identity_by_bot_user(&bot_id, target_user)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(HandlerOutcome::Ack);
        };
        if identity.user_id != thread_user {
            return Ok(HandlerOutcome::Ack);
        }

        // Source check: an unreadable source, or a channel source,
        // keeps the reply in the app.
        let source = sqlx::query(
            r#"SELECT "id", "blocks"::text AS blocks_text FROM "messages"
               WHERE "runId" = $1 AND "role" = 'user' ORDER BY "seq" ASC LIMIT 1"#,
        )
        .bind(run_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| e.to_string())?;
        if let Some(source) = source {
            let source_id: String = source.try_get("id").map_err(|e| e.to_string())?;
            let source_text: String = source.try_get("blocks_text").map_err(|e| e.to_string())?;
            let Some(blocks) = self.open_blocks(&space_id, &thread_id, &source_id, &source_text)
            else {
                return Ok(HandlerOutcome::Ack);
            };
            let has_channel = blocks
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .any(|b| b.get("kind").and_then(Value::as_str) == Some("channel_message"))
                })
                .unwrap_or(false);
            if has_channel {
                tracing::debug!(run_id, "messaging.reply: channel source stays in app (deferred)");
                return Ok(HandlerOutcome::Ack);
            }
        }

        let bot_messages = sqlx::query(
            r#"SELECT "id", "blocks"::text AS blocks_text FROM "messages"
               WHERE "runId" = $1 AND "role" = 'bot' ORDER BY "seq" ASC"#,
        )
        .bind(run_id)
        .fetch_all(&pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut opened: Vec<(String, Value)> = Vec::new();
        for message in &bot_messages {
            let message_id: String = message.try_get("id").map_err(|e| e.to_string())?;
            let text: String = message.try_get("blocks_text").map_err(|e| e.to_string())?;
            if let Some(blocks) = self.open_blocks(&space_id, &thread_id, &message_id, &text) {
                opened.push((message_id, blocks));
            }
        }
        let linked = linked_page_ids(&opened.iter().map(|(_, b)| b.clone()).collect::<Vec<_>>());

        let descriptor = PLATFORM_DESCRIPTORS
            .iter()
            .find(|d| d.id == identity.provider.as_str());
        let outbound_spec = descriptor.and_then(|d| d.outbound);
        let markdown = outbound_spec.map(|s| s.markdown).unwrap_or(false);
        let web_origin = std::env::var("WEB_ORIGIN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| v.trim_end_matches('/').to_owned());
        let page_link = |title: &str, page_id: &str| -> String {
            match &web_origin {
                Some(origin) => {
                    let href = format!(
                        "{origin}{}",
                        rakazo_contracts::artifacts::page_web_app_url(page_id, Some(&space_id))
                    );
                    if markdown {
                        format!("[{title}]({href})")
                    } else {
                        format!("{title} ({href})")
                    }
                }
                None => title.to_owned(),
            }
        };
        let app_url = web_origin
            .as_ref()
            .map(|origin| format!("{origin}/app/{}", encode_uri_component(&bot_id)));

        // One row per message part; a reply whose first part is
        // already recorded keeps no further parts (recordReplies
        // split guard). File rows are deferred (logged, in-app only).
        let mut rows: Vec<NewOutboundRow> = Vec::new();
        let mut first_keys: Vec<String> = Vec::new();
        let mut per_message_parts: Vec<(String, Vec<NewOutboundRow>)> = Vec::new();
        for (message_id, blocks) in &opened {
            let body = extract_outbound_text(
                blocks,
                &linked,
                Some(&page_link),
                app_url.as_deref(),
            );
            let parts = split_outbound_body(outbound_spec.as_ref(), &body);
            let files = count_artifact_refs(blocks);
            if files > 0 {
                tracing::warn!(
                    run_id,
                    message_id,
                    files,
                    "messaging.reply: file attachments deferred; text parts still recorded"
                );
            }
            let part_rows: Vec<NewOutboundRow> = parts
                .iter()
                .enumerate()
                .map(|(index, part)| NewOutboundRow {
                    id: random_outbound_id(),
                    idempotency_key: if index == 0 {
                        format!("msg:{message_id}")
                    } else {
                        format!("msg:{message_id}:{}", index + 1)
                    },
                    kind: "dm".to_owned(),
                    identity_id: Some(identity.id.clone()),
                    thread_id: None,
                    body: part.clone(),
                    source_message_id: Some(message_id.clone()),
                })
                .collect();
            if let Some(first) = part_rows.first() {
                first_keys.push(first.idempotency_key.clone());
            }
            per_message_parts.push((message_id.clone(), part_rows));
        }
        for (_, part_rows) in &per_message_parts {
            rows.extend(part_rows.iter().cloned());
        }

        let mut created: Vec<String> = Vec::new();
        if !rows.is_empty() {
            let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
            let recorded: HashSet<String> = if first_keys.is_empty() {
                HashSet::new()
            } else {
                let keys: Vec<String> = sqlx::query_scalar(
                    r#"SELECT "idempotencyKey" FROM "messaging_outbound" WHERE "idempotencyKey" = ANY($1)"#,
                )
                .bind(&first_keys)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .collect();
                keys.into_iter().collect()
            };
            let filtered: Vec<NewOutboundRow> = per_message_parts
                .iter()
                .flat_map(|(_, part_rows)| {
                    let split = part_rows
                        .first()
                        .map(|r| recorded.contains(&r.idempotency_key))
                        .unwrap_or(false);
                    if split {
                        Vec::new()
                    } else {
                        part_rows.clone()
                    }
                })
                .collect();
            if !filtered.is_empty() {
                created = self
                    .repo
                    .record_in(
                        &mut tx,
                        &Lane::Dm(identity.id.clone()),
                        &filtered,
                        false,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
            }
            tx.commit().await.map_err(|e| e.to_string())?;
        }

        // TS stamps messagingMirroredAt for messaging-trigger runs
        // once recording was attempted against a linked identity.
        if let Err(error) = sqlx::query(
            "UPDATE public.rakazo_runs SET messaging_mirrored_at = now() WHERE run_id = $1",
        )
        .bind(run_id)
        .execute(&pool)
        .await
        {
            tracing::warn!(error = %error, run_id, "messaging mirrored stamp failed");
        }

        // Drain the lane now (TS `send(lanes)`); failures stay with
        // the backup jobs record_in scheduled.
        let drain_id = match created.first() {
            Some(id) => Some(id.clone()),
            None => match rows.first() {
                Some(row) => self
                    .repo
                    .id_by_idempotency_key(&row.idempotency_key)
                    .await
                    .map_err(|e| e.to_string())?,
                None => None,
            },
        };
        if let Some(drain_id) = drain_id
            && let Err(error) = self.send_job(&drain_id, None, queue).await
        {
            tracing::warn!(error = %error, run_id, "messaging.reply direct drain failed; backup job remains");
        }
        Ok(HandlerOutcome::Ack)
    }
}

/// The `messaging.reply` job handler (TS `background-job-handlers.ts`).
pub fn messaging_reply_handler(delivery: Arc<MessagingDelivery>) -> JobHandler {
    Arc::new(move |ctx, job| {
        let delivery = Arc::clone(&delivery);
        Box::pin(async move {
            let run_id = job
                .payload
                .get("runId")
                .and_then(Value::as_str)
                .or_else(|| {
                    job.payload
                        .get("json")
                        .and_then(|j| j.get("runId"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("")
                .to_owned();
            if run_id.is_empty() {
                return Ok(HandlerOutcome::Ack);
            }
            delivery.deliver_run(&run_id, &ctx.queue).await
        })
    })
}

#[cfg(test)]

mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct FakeTransport {
        responses: Mutex<VecDeque<TransportResponse>>,
        calls: Mutex<Vec<RequestSpec>>,
    }

    impl MessagingTransport for FakeTransport {
        fn execute(&self, spec: &RequestSpec, _timeout: Duration) -> TransportFuture<'_> {
            self.calls.lock().unwrap().push(spec.clone());
            let resp = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("fake transport response queued");
            Box::pin(async move { Ok(resp) })
        }
    }

    fn creds() -> EnvProviderCredentials {
        EnvProviderCredentials::from_map(HashMap::from([
            ("TELEGRAM_BOT_TOKEN".to_owned(), "tok123".to_owned()),
            ("SLACK_BOT_TOKEN".to_owned(), "xoxb-test".to_owned()),
            ("SENDBLUE_API_KEY_ID".to_owned(), "kid".to_owned()),
            ("SENDBLUE_API_SECRET".to_owned(), "sec".to_owned()),
            ("WHATSAPP_ACCESS_TOKEN".to_owned(), "wa-token".to_owned()),
            ("WHATSAPP_PHONE_NUMBER_ID".to_owned(), "pn-1".to_owned()),
        ]))
    }

    #[test]
    fn dm_specs_build_per_provider() {
        let c = creds();
        let tg = c
            .spec(&SendTarget::Dm {
                provider: "telegram".into(),
                address: "42".into(),
                dm_thread_id: Some("telegram:42".into()),
                body: "hello".into(),
                idempotency_key: "k1".into(),
            })
            .unwrap();
        assert!(tg.url.contains("bottok123/sendMessage"), "{}", tg.url);
        assert_eq!(tg.body["chat_id"], "42");

        let slack = c
            .spec(&SendTarget::Dm {
                provider: "slack".into(),
                address: "U1".into(),
                dm_thread_id: Some("slack:D9".into()),
                body: "hi".into(),
                idempotency_key: "k2".into(),
            })
            .unwrap();
        assert_eq!(slack.body["channel"], "D9");

        // Slack DMs need the opened conversation id; no fabrication.
        assert!(c
            .spec(&SendTarget::Dm {
                provider: "slack".into(),
                address: "U1".into(),
                dm_thread_id: None,
                body: "hi".into(),
                idempotency_key: "k3".into(),
            })
            .is_err());

        let sb = c
            .spec(&SendTarget::Dm {
                provider: "sendblue".into(),
                address: "+15551234567".into(),
                dm_thread_id: None,
                body: "yo".into(),
                idempotency_key: "k4".into(),
            })
            .unwrap();
        assert_eq!(sb.header("sb-api-key-id"), Some("kid"));
        assert_eq!(sb.body["number"], "+15551234567");

        // WhatsApp groups are not a live thread path.
        assert!(c
            .spec(&SendTarget::Thread {
                provider: "whatsapp".into(),
                thread_id: "whatsapp:123".into(),
                body: "hi".into(),
                idempotency_key: "k5".into(),
            })
            .is_err());
        assert!(c
            .spec(&SendTarget::Dm {
                provider: "carrier-pigeon".into(),
                address: "x".into(),
                dm_thread_id: None,
                body: "hi".into(),
                idempotency_key: "k6".into(),
            })
            .is_err());
    }

    #[tokio::test]
    async fn execute_classifies_provider_answers() {
        let spec = telegram_send_message("tok", "42", "hello");
        let fake = FakeTransport {
            responses: Mutex::new(VecDeque::from([
                TransportResponse {
                    status: 503,
                    retry_after: None,
                    body: Value::Null,
                },
                TransportResponse {
                    status: 200,
                    retry_after: None,
                    body: serde_json::json!({"ok": true, "result": {"message_id": 777}}),
                },
                TransportResponse {
                    status: 400,
                    retry_after: None,
                    body: serde_json::json!({"ok": false, "description": "chat not found"}),
                },
                TransportResponse {
                    status: 429,
                    retry_after: Some(Duration::from_secs(30)),
                    body: Value::Null,
                },
            ])),
            calls: Mutex::new(Vec::new()),
        };
        match execute_spec(&fake, &spec).await {
            Err(SendOutcome::Error { permanent: false, .. }) => {}
            other => panic!("503 must be transient, got {}", matches!(other, Ok(_))),
        }
        let (handle, _) = execute_spec(&fake, &spec).await.unwrap();
        assert_eq!(handle, "777");
        match execute_spec(&fake, &spec).await {
            Err(SendOutcome::Error { permanent: true, .. }) => {}
            _ => panic!("400 must be permanent"),
        }
        match execute_spec(&fake, &spec).await {
            Err(SendOutcome::Error {
                permanent: false,
                retry_after_ms: Some(30_000),
                ..
            }) => {}
            _ => panic!("429 must be transient with retry-after"),
        }
        assert_eq!(fake.calls.lock().unwrap().len(), 4);
    }

    #[test]
    fn unsolicited_and_special_keys_classify() {
        assert!(is_unsolicited_direct_key("invite:abc"));
        assert!(is_unsolicited_direct_key("command:connected:1"));
        assert!(!is_unsolicited_direct_key("msg:m1:text:0"));
        assert!(is_connect_key("connect:b1:b2"));
        assert!(is_file_key("msg:m1:file:a1"));
        assert!(!is_file_key("msg:m1:text:0"));
        assert_eq!(provider_of_thread_id("slack:C1"), "slack");
        assert_eq!(provider_of_thread_id("sendblue:g:xx"), "sendblue");
    }

    #[test]
    fn page_links_convert_outside_code() {
        assert_eq!(
            page_links_as_titles("See [the page](page:p1) now.", None),
            "See the page now."
        );
        assert_eq!(
            page_links_as_titles("See [the page](page:p1) now.", Some(&|t: &str, id: &str| {
                format!("[{t}](https://x/{id})")
            })),
            "See [the page](https://x/p1) now."
        );
        // Fenced and inline code stay as written.
        assert_eq!(
            page_links_as_titles("```\n[a](page:p1)\n```\n[b](page:p2)", None),
            "```\n[a](page:p1)\n```\nb"
        );
        assert_eq!(
            page_links_as_titles("`[a](page:p1)` [b](page:p2)", None),
            "`[a](page:p1)` b"
        );
        // Escaped bracket does not open a link.
        assert_eq!(
            page_links_as_titles("\\[a](page:p1)", None),
            "\\[a](page:p1)"
        );
        // Non-page links untouched.
        assert_eq!(
            page_links_as_titles("[a](https://example.com)", None),
            "[a](https://example.com)"
        );
    }

    #[test]
    fn extract_text_products_and_linked_pages() {
        let linked: HashSet<String> = ["p1".to_owned()].into_iter().collect();
        let blocks = serde_json::json!([
            {"kind": "text", "text": "Intro [Pg](page:p1)"},
            {"kind": "products", "items": [
                {"title": "Widget", "variant": "Large", "price": "$5", "inStock": false, "store": "Shop", "href": "https://x.test/w"}
            ]},
            {"kind": "page", "pageId": "p1", "title": "Linked Page"},
            {"kind": "page", "pageId": "p2", "title": "Solo Page"},
            {"kind": "app"},
            {"kind": "image", "artifactId": "a1"}
        ]);
        let text = extract_outbound_text(&blocks, &linked, None, None);
        assert_eq!(
            text,
            "Intro Pg\nWidget (Large): $5, out of stock (Shop) (https://x.test/w)\nSolo Page\nA connected app sent a card. (Open it in the app.)"
        );
        assert_eq!(count_artifact_refs(&blocks), 1);
    }
}

