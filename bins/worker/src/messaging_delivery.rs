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
    sendblue_transport, slack_post_message, telegram_send_message, whatsapp_send_text,
    RequestSpec, PLATFORM_DESCRIPTORS,
};
use rakazo_db::messaging_outbound::{
    lane_space_id, ClaimOutcome, DM_CAP_RECHECK_MS, DM_OUTBOUND_CAP, Lane,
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
}

impl MessagingDelivery {
    pub fn new(
        repo: MessagingOutboundRepository,
        transport: Arc<dyn MessagingTransport>,
        creds: Arc<dyn ProviderCredentials>,
    ) -> Self {
        Self {
            repo,
            transport,
            creds,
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
}

