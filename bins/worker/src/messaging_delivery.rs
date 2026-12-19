//! TS source: ~/projects/rakazo/packages/adapters/src/messaging/
//! messaging-outbound-queue.ts (`sendJob`/`drainLane`/`sendRow`/
//! `sendToThread`) with job handlers from
//! runs/wakeups/background-job-handlers.ts (`messaging.send`).
//!
//! MSG-4 completes the queue around the recorded rows: the
//! `ChatSender` port (`mod port`), direct-thread opening (Q4),
//! file rows with their failure notice (Q5/Q6), connect invites
//! sent under the connection lock (Q7/Q8), the paused-provider
//! hold (Q10), late settlement past the claim deadline (Q12),
//! settlement retries (Q13), delivery-status application and the
//! stalled-rows sweep (Q15-Q18, in `rakazo_db`). Platform request
//! builders live in `crates/adapters/src/messaging_rest.rs`;
//! `messaging.reply` materialization is in `mirror`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::messaging_delivery::port::{DeploymentPausedProbe, RestChatSender};
use chrono::{DateTime, Utc};
use rakazo_adapters::messaging_rest::{
    RequestSpec, linq_whatsapp_post_message, sendblue_send_group_message, sendblue_send_message,
    slack_post_message, telegram_send_message, whatsapp_send_text,
};
use rakazo_db::messaging_outbound::{
    ClaimOutcome, DM_CAP_RECHECK_MS, Lane, MessagingOutboundRepository, OutboundRow,
    SEND_STALE_MARGIN_MS, SEND_STALE_MS, STALLED_OUTBOUND_MS, SWEEP_BATCH,
    database_capacity_backoff_ms, lane_space_id, log_unreadable_outbound,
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
/// A multipart/form-data request (provider file posts: Telegram
/// documents, WhatsApp media upload).
#[derive(Debug, Clone)]
pub struct MultipartRequest {
    pub provider: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub text_fields: Vec<(String, String)>,
    pub file_field: String,
    pub file_name: String,
    pub file_mime: String,
    pub file_bytes: Vec<u8>,
}

/// A raw-byte request (Slack's upload URL accepts the file bytes
/// directly, octet-stream).
#[derive(Debug, Clone)]
pub struct RawRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub trait MessagingTransport: Send + Sync {
    fn execute(&self, spec: &RequestSpec, timeout: Duration) -> TransportFuture<'_>;
    fn execute_multipart<'a>(
        &'a self,
        request: &'a MultipartRequest,
        timeout: Duration,
    ) -> TransportFuture<'a>;
    fn execute_raw<'a>(&'a self, request: &'a RawRequest, timeout: Duration)
    -> TransportFuture<'a>;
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
    fn execute_multipart<'a>(
        &'a self,
        request: &'a MultipartRequest,
        timeout: Duration,
    ) -> TransportFuture<'a> {
        let client = self.client.clone();
        let request = request.clone();
        Box::pin(async move {
            let mut form = reqwest::multipart::Form::new();
            for (name, value) in &request.text_fields {
                form = form.text(name.clone(), value.clone());
            }
            let file = reqwest::multipart::Part::bytes(request.file_bytes)
                .file_name(request.file_name.clone())
                .mime_str(&request.file_mime)
                .map_err(|_| "provider request failed".to_owned())?;
            form = form.part(request.file_field.clone(), file);
            let mut req = client.post(&request.url).timeout(timeout).multipart(form);
            for (name, value) in &request.headers {
                req = req.header(name.as_str(), value.as_str());
            }
            let resp = req
                .send()
                .await
                .map_err(|_| "provider request failed".to_owned())?;
            finish_response(resp).await
        })
    }

    fn execute_raw<'a>(
        &'a self,
        request: &'a RawRequest,
        timeout: Duration,
    ) -> TransportFuture<'a> {
        let client = self.client.clone();
        let request = request.clone();
        Box::pin(async move {
            let method = match request.method.to_ascii_uppercase().as_str() {
                "PUT" => reqwest::Method::PUT,
                "PATCH" => reqwest::Method::PATCH,
                "DELETE" => reqwest::Method::DELETE,
                "GET" => reqwest::Method::GET,
                _ => reqwest::Method::POST,
            };
            let mut req = client
                .request(method, &request.url)
                .timeout(timeout)
                .body(request.body);
            for (name, value) in &request.headers {
                req = req.header(name.as_str(), value.as_str());
            }
            let resp = req
                .send()
                .await
                .map_err(|_| "provider request failed".to_owned())?;
            finish_response(resp).await
        })
    }
}

async fn finish_response(resp: reqwest::Response) -> Result<TransportResponse, String> {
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
            .filter_map(|k| {
                std::env::var(k)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .map(|v| ((*k).to_owned(), v))
            })
            .collect();
        Self { vars }
    }

    pub fn from_map(vars: HashMap<String, String>) -> Self {
        Self { vars }
    }

    /// The Telegram bot token for file posts (MSG-4 attachments).
    pub fn telegram_bot_token(&self) -> Result<String, String> {
        Ok(self.get("TELEGRAM_BOT_TOKEN")?.to_owned())
    }

    /// WhatsApp access token, API base and sending number id.
    pub fn whatsapp_access(&self) -> Result<(String, Option<String>, String), String> {
        Ok((
            self.get("WHATSAPP_ACCESS_TOKEN")?.to_owned(),
            self.vars.get("WHATSAPP_API_URL").cloned(),
            self.get("WHATSAPP_PHONE_NUMBER_ID")?.to_owned(),
        ))
    }

    /// Sendblue API base, key id, secret and sending number.
    pub fn sendblue_access(&self) -> Result<(String, String, String, Option<String>), String> {
        Ok((
            self.vars
                .get("SENDBLUE_API_BASE_URL")
                .cloned()
                .unwrap_or_else(|| "https://api.sendblue.com".to_owned()),
            self.get("SENDBLUE_API_KEY_ID")?.to_owned(),
            self.get("SENDBLUE_API_SECRET")?.to_owned(),
            self.vars.get("SENDBLUE_PHONE_NUMBER").cloned(),
        ))
    }

    /// The Slack bot token for `conversations.open` (Q4).
    pub fn slack_bot_token(&self) -> Result<String, String> {
        Ok(self.get("SLACK_BOT_TOKEN")?.to_owned())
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
                    Ok(slack_post_message(
                        self.get("SLACK_BOT_TOKEN")?,
                        &channel,
                        body,
                        false,
                    ))
                }
                "telegram" => {
                    let chat = dm_thread_id
                        .as_deref()
                        .map(provider_suffix)
                        .unwrap_or_else(|| address.clone());
                    Ok(telegram_send_message(
                        self.get("TELEGRAM_BOT_TOKEN")?,
                        &chat,
                        body,
                    ))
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
                    let parsed =
                        rakazo_adapters::messaging_rest::decode_sendblue_thread_id(thread_id)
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

pub struct MessagingDelivery {
    repo: MessagingOutboundRepository,
    sender: Arc<dyn ChatSender>,
    artifacts: Arc<dyn ArtifactReader>,
    ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    sweep_cursor: Mutex<Option<(DateTime<Utc>, String)>>,
    /// Claim lifetime for the send deadline race (Q12); production
    /// is `SEND_STALE_MS`, tests shorten it.
    send_stale_ms: i64,
}

/// The backup job driving one drain (when there is one).
struct DrainJob<'a> {
    row: &'a OutboundRow,
    attempt: Option<(i32, i32)>,
    queue: &'a WorkerQueue,
}

impl MessagingDelivery {
    /// Production construction over the REST pair: env credentials,
    /// HTTP transport, deployment pause probe and local artifacts.
    pub fn new(
        repo: MessagingOutboundRepository,
        transport: Arc<dyn MessagingTransport>,
        creds: Arc<EnvProviderCredentials>,
        ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    ) -> Self {
        let secret = std::env::var("BETTER_AUTH_SECRET")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let paused: Arc<dyn crate::messaging_delivery::port::PausedProbe> =
            Arc::new(DeploymentPausedProbe::new(repo.pool().clone(), secret));
        let sender = Arc::new(RestChatSender::new(creds, transport, paused));
        let artifacts = Arc::new(LocalArtifactReader::new(
            rakazo_db::artifact_files::ArtifactFiles::from_env(),
            repo.pool().clone(),
            ring.clone(),
        ));
        Self::with_sender(repo, sender, artifacts, ring)
    }

    /// Construction over an explicit sender and artifact reader
    /// (tests; production uses `new`).
    pub fn with_sender(
        repo: MessagingOutboundRepository,
        sender: Arc<dyn ChatSender>,
        artifacts: Arc<dyn ArtifactReader>,
        ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    ) -> Self {
        Self {
            repo,
            sender,
            artifacts,
            ring,
            sweep_cursor: Mutex::new(None),
            send_stale_ms: rakazo_db::messaging_outbound::SEND_STALE_MS,
        }
    }

    /// Overrides the claim lifetime the send deadline races
    /// against (tests; production keeps `SEND_STALE_MS`).
    pub fn with_send_stale_ms(mut self, ms: i64) -> Self {
        self.send_stale_ms = ms;
        self
    }

    async fn lane_paused(&self, lane: &Lane) -> Result<bool, sqlx::Error> {
        match lane_space_id(self.repo.pool(), lane).await? {
            Some(space_id) => self.repo.space_paused(&space_id).await,
            None => Ok(false),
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

    /// Records how a claimed send ended, retrying the write while
    /// the claim is still this sender's (TS `settle`, Q13): a
    /// message that went out must not be left claimed for its
    /// backup job to send again. Gives up 60 s past the claim's
    /// stale time; `false` means the claim was lost.
    async fn settle_with_retry<F, Fut>(
        &self,
        row: &OutboundRow,
        claimed_at: DateTime<Utc>,
        mut settle: F,
    ) -> Result<bool, String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<bool, sqlx::Error>> + Send,
    {
        let give_up_at = claimed_at
            + chrono::Duration::milliseconds(SEND_STALE_MS)
            + chrono::Duration::seconds(60);
        let mut attempt = 0_u32;
        loop {
            match settle().await {
                Ok(settled) => return Ok(settled),
                Err(error) => {
                    let wait_ms = database_capacity_backoff_ms(attempt);
                    let wake_at = Utc::now() + chrono::Duration::milliseconds(wait_ms);
                    if wake_at >= give_up_at {
                        tracing::warn!(
                            outbound_id = %row.id,
                            error = %error,
                            "messaging outbound settlement gave up"
                        );
                        return Err("outbound settlement failed".to_owned());
                    }
                    tokio::time::sleep(Duration::from_millis(wait_ms as u64)).await;
                    attempt += 1;
                }
            }
        }
    }

    /// Sends what the conversations have queued, in order, from
    /// this process (TS `send`). Never fails the caller: what this
    /// process cannot send stays with its backup job.
    pub async fn send_lanes(&self, lanes: &[Lane]) {
        let mut seen: Vec<&Lane> = Vec::new();
        for lane in lanes {
            if seen.contains(&lane) {
                continue;
            }
            seen.push(lane);
            match self.lane_paused(lane).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(error = %error, "messaging outbound send error");
                    continue;
                }
            }
            if let Err(error) = self.drain_lane(lane, None).await {
                tracing::warn!(error = %error, "messaging outbound send error");
            }
        }
    }

    /// The backup job for one outgoing message (TS `sendJob`).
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
        self.drain_lane(
            &lane,
            Some(DrainJob {
                row: &row,
                attempt,
                queue,
            }),
        )
        .await
    }

    /// Sends one conversation's rows in order until it is empty or
    /// has to wait (TS `drainLane`). `job` is the backup job driving
    /// this drain, when there is one.
    async fn drain_lane(
        &self,
        lane: &Lane,
        job: Option<DrainJob<'_>>,
    ) -> Result<HandlerOutcome, String> {
        let (job_row_id, attempt, queue) = match job {
            Some(job) => (Some(job.row.id.clone()), job.attempt, Some(job.queue)),
            None => (None, None, None),
        };
        loop {
            let claim = self
                .repo
                .claim_head(lane, job_row_id.as_deref())
                .await
                .map_err(|_| "outbound claim failed".to_owned())?;
            match claim {
                ClaimOutcome::Empty => return Ok(HandlerOutcome::Ack),
                ClaimOutcome::Blocked { retry_at } => {
                    // Own backup job: move itself up (attempts reset
                    // by the replace-key enqueue, as Graphile does).
                    if let (Some(queue), Some(row_id)) = (queue, job_row_id.as_deref())
                        && let Err(e) = self.requeue(queue, row_id, retry_at).await
                    {
                        tracing::warn!(error = %e, "messaging blocked requeue failed");
                    }
                    return Ok(HandlerOutcome::Ack);
                }
                ClaimOutcome::Claimed { row, claimed_at } => {
                    let own = job_row_id.as_deref() == Some(row.id.as_str());
                    // The claim's last moment: past it, the backup
                    // job may send the row again (Q12).
                    let deadline = claimed_at
                        + chrono::Duration::milliseconds(self.send_stale_ms - SEND_STALE_MARGIN_MS);
                    let repo_c = self.repo.clone();
                    let sender_c = Arc::clone(&self.sender);
                    let artifacts_c = Arc::clone(&self.artifacts);
                    let row_c = (*row).clone();
                    let work = tokio::spawn(async move {
                        deliver_row(&repo_c, sender_c.as_ref(), artifacts_c.as_ref(), &row_c).await
                    });
                    let remaining = (deadline - Utc::now()).to_std().unwrap_or(Duration::ZERO);
                    let mut work = work;
                    let outcome = match tokio::time::timeout(remaining, &mut work).await {
                        Ok(joined) => match joined {
                            Ok(outcome) => outcome,
                            Err(_) => transient_error("messaging send task failed".to_owned()),
                        },
                        Err(_) => {
                            tracing::warn!(
                                outbound_id = %row.id,
                                "messaging send still running past its time; its backup job takes over"
                            );
                            if own && let Some(queue) = queue {
                                let at = deadline
                                    + chrono::Duration::milliseconds(SEND_STALE_MARGIN_MS + 5_000);
                                if let Err(e) = self.requeue(queue, &row.id, at).await {
                                    tracing::warn!(error = %e, "messaging unsettled requeue failed");
                                }
                            }
                            // The call keeps running; a late success
                            // is recorded against this claim and the
                            // lane carries on from there.
                            let repo_l = self.repo.clone();
                            let sender_l = Arc::clone(&self.sender);
                            let artifacts_l = Arc::clone(&self.artifacts);
                            let ring_l = self.ring.clone();
                            let row_l = (*row).clone();
                            let lane_l = lane.clone();
                            tokio::spawn(async move {
                                if let Ok(outcome) = work.await {
                                    settle_late(
                                        repo_l,
                                        sender_l,
                                        artifacts_l,
                                        ring_l,
                                        row_l,
                                        claimed_at,
                                        outcome,
                                        lane_l,
                                    )
                                    .await;
                                }
                            });
                            return Ok(HandlerOutcome::Ack);
                        }
                    };
                    match outcome {
                        RowOutcome::Held => {
                            self.repo
                                .release_held(&row, claimed_at)
                                .await
                                .map_err(|e| e.to_string())?;
                            if own && let Some(queue) = queue {
                                let at =
                                    Utc::now() + chrono::Duration::milliseconds(DM_CAP_RECHECK_MS);
                                if let Err(e) = self.requeue(queue, &row.id, at).await {
                                    tracing::warn!(error = %e, "messaging held requeue failed");
                                }
                            }
                            return Ok(HandlerOutcome::Ack);
                        }
                        RowOutcome::Error {
                            permanent,
                            retry_after_ms,
                            message,
                            attachment_name,
                        } => {
                            let last =
                                own && attempt.map(|(number, max)| number >= max).unwrap_or(false);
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
                                    + chrono::Duration::milliseconds(retry_after_ms.unwrap_or(0));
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
                            self.settle_with_retry(&row, claimed_at, || {
                                self.repo.finish_failed_with_notice(
                                    &row,
                                    claimed_at,
                                    attachment_name.as_deref(),
                                )
                            })
                            .await?;
                        }
                        RowOutcome::Failed => {
                            self.settle_with_retry(&row, claimed_at, || {
                                self.repo.finish_failed(&row, claimed_at)
                            })
                            .await?;
                        }
                        RowOutcome::Sent {
                            handle,
                            provider,
                            transport,
                        } => {
                            self.settle_with_retry(&row, claimed_at, || {
                                self.repo.finish_sent(
                                    &row,
                                    claimed_at,
                                    provider.as_deref(),
                                    &handle,
                                    transport.as_deref(),
                                )
                            })
                            .await?;
                        }
                    }
                }
            }
        }
    }

    /// Safety sweep, one page per call (TS `sweepStalled`, Q17/Q18):
    /// a message waiting long after its last change whose backup
    /// job is gone, or held by a worker that died, gets a fresh
    /// one; stale early receipts are pruned in the same pass.
    pub async fn sweep_stalled(
        &self,
        queue: &WorkerQueue,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        let before = now - chrono::Duration::milliseconds(STALLED_OUTBOUND_MS);
        let cursor = {
            let guard = self
                .sweep_cursor
                .lock()
                .map_err(|_| "messaging sweep cursor poisoned".to_owned())?;
            guard.clone()
        };
        let page = self
            .repo
            .stalled(before, cursor.as_ref().map(|(at, id)| (*at, id.as_str())))
            .await
            .map_err(|e| e.to_string())?;
        for (id, _) in &page {
            let job = Job {
                name: MESSAGING_SEND_TASK.to_owned(),
                payload: serde_json::json!({ "outboundId": id }),
                queue_name: None,
                available_at: Some(now),
                max_attempts: Some(rakazo_db::messaging_outbound::SEND_MAX_ATTEMPTS),
                replace_key: Some(rakazo_db::messaging_outbound::send_job_key(id)),
            };
            queue
                .enqueue_keep_existing(&job, Some(before))
                .await
                .map_err(|e| e.to_string())?;
        }
        let next_cursor = if page.len() as i64 >= SWEEP_BATCH {
            page.last().map(|(id, at)| (*at, id.clone()))
        } else {
            None
        };
        *self
            .sweep_cursor
            .lock()
            .map_err(|_| "messaging sweep cursor poisoned".to_owned())? = next_cursor;
        if let Err(error) =
            rakazo_db::messaging_delivery_status::prune_stale_receipts(self.repo.pool(), now).await
        {
            tracing::warn!(error = %error, "messaging delivery receipt prune error");
        }
        Ok(())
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

/// The stalled-rows sweep loop (Q17): one page per tick beside
/// the other periodic passes.
pub fn spawn_sweep_loop(
    delivery: Arc<MessagingDelivery>,
    queue: Arc<WorkerQueue>,
    stopping: rakazo_adapters::AbortSignal,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while !stopping.is_aborted() {
            if let Err(error) = delivery.sweep_stalled(&queue, Utc::now()).await {
                tracing::warn!(error = %error, "messaging outbound sweep failed");
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !stopping.is_aborted() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    })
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
            if let Some(delay) =
                rakazo_db::space_hold::paused_hold_secs(delivery.repo.pool(), space_id.as_deref())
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

mod deliver;

pub use deliver::{ArtifactReader, LocalArtifactReader};

use deliver::{RowOutcome, deliver_row, settle_late, transient_error};

pub mod port;

pub const MESSAGING_REPLY_TASK: &str = "messaging.reply";

mod mirror;

pub use mirror::{PageLinkRenderer, messaging_reply_handler, page_links_as_titles, reply_job_key};
pub use port::{
    Attachment, ChatSendError, ChatSender, ProviderCapabilities, SendRequest, SentMessage,
};

#[cfg(test)]
mod tests;
