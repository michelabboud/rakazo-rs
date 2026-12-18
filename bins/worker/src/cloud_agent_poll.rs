//! The `cloud_agent.poll` job and its reconcile
//! pass (TOOL-24): one persisted intent at a time
//! under the row lease `cloud-agent:<id>`, every
//! write fenced by `(id, version)` and checked
//! against the lease in the same transaction. TS
//! source: `cloud-agent-poll.ts` and
//! `reconcileCloudAgents` in `cloud-agent-service.ts`.
//! Provider text never enters a log, card, or
//! prompt: the wake prompt carries id and status only.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use rakazo_adapters::cloud_agents::{
    CloudAgentActor, CloudAgentConnection, CloudAgentError, CloudAgentImage, CloudAgentProvider,
    CloudAgentStatus, CloudCallContext, LaunchRequest, RejectReason, ReplyRequest, RetryReason,
    Snapshot, USER_CLOUD_AGENT_KEY_PREFIX, cloud_agent_https_url, cloud_agents_enabled,
};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::cloud_agents::{
    CloudAgentRow, CloudAgentUpdate, block_json,
};
use rakazo_db::leases::{HeldLease, LeaseError, assert_held, with_lease};
use rakazo_db::queue::{Job, PgJobQueue};

use crate::dispatch::{HandlerOutcome, JobHandler};

pub const TASK: &str = "cloud_agent.poll";

const FOLLOWUP_SETTLE: Duration = Duration::from_secs(5 * 60);
const LEASE_TTL: Duration = Duration::from_secs(90);
const TURN_BUDGET: Duration = Duration::from_secs(60);

/// Everything the poll needs: the pool, the wear
/// queue, the content ring for card seams, the
/// deployment connection, and the user's-own seam.
pub struct CloudAgentPollDeps {
    pub pool: PgPool,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub queue: Arc<PgJobQueue>,
    pub deployment: Option<Arc<CloudAgentConnection>>,
    pub user_cloud_agents: Option<Arc<dyn rakazo_adapters::cloud_agents::UserCloudAgents>>,
}

impl CloudAgentPollDeps {
    pub fn new(pool: PgPool, queue: Arc<PgJobQueue>) -> Self {
        let env: std::collections::HashMap<String, String> = std::env::vars().collect();
        Self {
            ring: rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
            deployment: rakazo_adapters::cloud_agents::env::create_cloud_agent_connection(&env)
                .map(Arc::new),
            pool,
            queue,
            user_cloud_agents: None,
        }
    }

    pub fn with_user_cloud_agents(
        mut self,
        seam: Option<Arc<dyn rakazo_adapters::cloud_agents::UserCloudAgents>>,
    ) -> Self {
        self.user_cloud_agents = seam;
        self
    }
}

/// The poll job for one agent (replace-keyed, so a
/// requeue replaces the pending poll in place).
pub fn poll_job(agent_id: &str, available_at: Option<DateTime<Utc>>) -> Job {
    Job {
        name: TASK.to_owned(),
        payload: json!({ "agentId": agent_id }),
        queue_name: None,
        available_at,
        max_attempts: None,
        replace_key: Some(format!("cloud_agent.poll:{agent_id}")),
    }
}

/// Queue a poll; a failure is logged and left to
/// the reconcile pass (the row is the outbox).
pub async fn enqueue_poll(queue: &PgJobQueue, agent_id: &str, available_at: Option<DateTime<Utc>>) {
    if let Err(error) = queue.enqueue(&poll_job(agent_id, available_at)).await {
        tracing::warn!(%error, agent_id, "cloud agent scheduling deferred to reconciliation");
    }
}

/// Why a poll could not finish: lease storage and
/// database failures retry through the queue.
#[derive(Debug)]
pub enum PollError {
    Lease(LeaseError),
    Storage(rakazo_db::error::DbError),
    Sqlx(sqlx::Error),
}

impl From<LeaseError> for PollError {
    fn from(error: LeaseError) -> Self {
        PollError::Lease(error)
    }
}

impl From<rakazo_db::error::DbError> for PollError {
    fn from(error: rakazo_db::error::DbError) -> Self {
        PollError::Storage(error)
    }
}

impl From<sqlx::Error> for PollError {
    fn from(error: sqlx::Error) -> Self {
        PollError::Sqlx(error)
    }
}

impl std::fmt::Display for PollError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PollError::Lease(error) => write!(formatter, "{error}"),
            PollError::Storage(error) => write!(formatter, "{error}"),
            PollError::Sqlx(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for PollError {}

type PollResult<T> = Result<T, PollError>;

/// The `cloud_agent.poll` handler over Postgres.
pub fn cloud_agent_poll_handler(deps: Arc<CloudAgentPollDeps>) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let deps = Arc::clone(&deps);
        Box::pin(async move {
            let payload = unwrap_payload(&job.payload);
            let Some(agent_id) = payload
                .get("agentId")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
            else {
                tracing::warn!(task = %job.name, "cloud_agent.poll malformed payload; dropping");
                return Ok(HandlerOutcome::Ack);
            };
            match poll_cloud_agent(&deps, &agent_id).await {
                Ok(()) => Ok(HandlerOutcome::Ack),
                Err(PollError::Lease(LeaseError::Held(_))) => Ok(HandlerOutcome::Ack),
                Err(error) => Err(error.to_string()),
            }
        })
    })
}

fn unwrap_payload(stored: &Value) -> Value {
    let Some(object) = stored.as_object() else {
        return stored.clone();
    };
    if let Some(payload) = object.get("payload").filter(|value| value.is_object()) {
        return payload.clone();
    }
    if let Some(json) = object.get("json").filter(|value| value.is_object()) {
        return json.clone();
    }
    if object.contains_key("__rakazoLog") {
        let mut payload = object.clone();
        payload.remove("__rakazoLog");
        return Value::Object(payload);
    }
    stored.clone()
}

/// The connection an agent was launched on, while
/// it may still be used for it (T24-4): the
/// deployment's when its key matches and it is
/// enabled here, else the person's own by key.
async fn cloud_agent_for(
    deps: &CloudAgentPollDeps,
    row: &CloudAgentRow,
) -> Option<Arc<CloudAgentConnection>> {
    if let Some(deployment) = &deps.deployment
        && deployment.key == row.provider_key
    {
        return cloud_agents_enabled(Some(deployment), &row.space_id)
            .then(|| Arc::clone(deployment));
    }
    if let Some(seam) = &deps.user_cloud_agents {
        let actor = CloudAgentActor {
            space_id: row.space_id.clone(),
            user_id: row.user_id.clone(),
            bot_ids: None,
        };
        return seam.for_key(&row.provider_key, &actor).await;
    }
    None
}

/// Reconcile one persisted intent. A lease
/// serializes remote mutations across workers.
pub async fn poll_cloud_agent(
    deps: &CloudAgentPollDeps,
    agent_id: &str,
) -> PollResult<()> {
    let mut conn = deps.pool.acquire().await?;
    let stored = rakazo_db::cloud_agents::find_by_id(&mut conn, agent_id).await?;
    let Some(stored) = stored else {
        return Ok(());
    };
    if stored.next_poll_at.is_none() {
        return Ok(());
    }
    let Some(connection) = cloud_agent_for(deps, &stored).await else {
        return Ok(());
    };
    let provider = connection.provider.clone();
    let pool = deps.pool.clone();
    let key = format!("cloud-agent:{agent_id}");
    with_lease::<_, _, _, _, (), PollError>(
        &pool,
        &key,
        LEASE_TTL,
        || async { Ok(true) },
        |lease| async move {
            let mut conn = deps
                .pool
                .acquire()
                .await
                .map_err(|error| PollError::Lease(LeaseError::Database(error)))?;
            let current = rakazo_db::cloud_agents::find_by_id(&mut conn, agent_id).await?;
            // Changed since the read: whatever
            // changed it scheduled its own poll.
            if let Some(current) = current
                && current.version == stored.version
            {
                reconcile(deps, &current, &lease, provider.as_ref()).await?;
            }
            Ok(())
        },
    )
    .await
}

fn call_context(row: &CloudAgentRow) -> CloudCallContext {
    CloudCallContext::new(
        row.id.clone(),
        row.space_id.clone(),
        row.user_id.clone(),
        row.bot_id.clone(),
    )
}

/// One provider call inside the turn budget: a
/// timeout answers unclear, never provider text.
async fn timed<T>(
    call: impl std::future::Future<Output = Result<T, CloudAgentError>>,
) -> Result<T, CloudAgentError> {
    match tokio::time::timeout(TURN_BUDGET, call).await {
        Ok(result) => result,
        Err(_) => Err(CloudAgentError::Unclear),
    }
}

fn rejected_status(reason: RejectReason) -> &'static str {
    match reason {
        RejectReason::Expired => "expired",
        _ => "failed",
    }
}

fn snapshot_data(snapshot: &Snapshot) -> CloudAgentUpdate {
    CloudAgentUpdate {
        title: Some(snapshot.title.clone()),
        status: Some(snapshot.status.as_str().to_owned()),
        url: Some(
            cloud_agent_https_url(&snapshot.url).unwrap_or_default(),
        ),
        branch: snapshot.branch.clone(),
        pr_url: snapshot
            .pr_url
            .as_ref()
            .map(|url| cloud_agent_https_url(url).unwrap_or_default()),
        latest_run_id: snapshot.latest_run_id.clone(),
        ..CloudAgentUpdate::default()
    }
}

fn images_of(value: Option<&Value>) -> Vec<CloudAgentImage> {
    let Some(list) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .map(|image| {
            if let Some(url) = image.get("url").and_then(Value::as_str) {
                CloudAgentImage::Url { url: url.to_owned() }
            } else {
                CloudAgentImage::Data {
                    mime_type: image
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    data: image
                        .get("data")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                }
            }
        })
        .collect()
}

fn launch_request_of(row: &CloudAgentRow) -> Option<LaunchRequest> {
    let prompt = row.launch_request.get("prompt").and_then(Value::as_str)?;
    Some(LaunchRequest {
        idempotency_key: row.id.clone(),
        prompt: prompt.to_owned(),
        repository: row
            .launch_request
            .get("repository")
            .and_then(Value::as_str)
            .map(str::to_owned),
        images: images_of(row.launch_request.get("images")),
        open_pr: row
            .launch_request
            .get("openPr")
            .and_then(Value::as_bool),
    })
}

fn followup_request_of(followup: &Value) -> Option<ReplyRequest> {
    let prompt = followup.get("prompt").and_then(Value::as_str)?;
    Some(ReplyRequest {
        prompt: prompt.to_owned(),
        images: images_of(followup.get("images")),
    })
}

/// A fenced write while this worker holds the
/// lease (TS `fenced`): lease row locked, then the
/// versioned update.
async fn fenced(
    deps: &CloudAgentPollDeps,
    row: &CloudAgentRow,
    lease: &HeldLease,
    update: &CloudAgentUpdate,
) -> PollResult<u64> {
    let mut tx = deps.pool.begin().await?;
    assert_held(&mut tx, lease).await?;
    let changed =
        rakazo_db::cloud_agents::update_fenced(&mut tx, &row.id, row.version, update).await?;
    tx.commit().await?;
    Ok(changed)
}

async fn retry_poll(
    deps: &CloudAgentPollDeps,
    row: &CloudAgentRow,
    lease: &HeldLease,
    retry_after: Option<Duration>,
    extra: CloudAgentUpdate,
) -> PollResult<()> {
    let factor = 1u64 << row.error_count.min(4) as u64;
    let backoff = Duration::from_millis(5_000 * factor).min(Duration::from_secs(60));
    let delay = match retry_after {
        Some(after) => after.max(backoff).min(Duration::from_secs(15 * 60)),
        None => backoff,
    };
    let next_poll_at = Utc::now() + delay;
    let mut update = extra;
    update.next_poll_at = Some(Some(next_poll_at.naive_utc()));
    update.error_count_inc = true;
    let changed = fenced(deps, row, lease, &update).await?;
    if changed > 0 {
        enqueue_poll(&deps.queue, &row.id, Some(next_poll_at)).await;
    }
    Ok(())
}

/// The fixed wake sentence (TS `cloudAgentWakePrompt`).
fn wake_prompt(agent_id: &str, status: &str) -> String {
    format!("Cloud agent {agent_id} is {status}. Use cloud_agent_status to inspect its result.")
}

struct Finished {
    seq: Option<i32>,
    wake_run_id: Option<String>,
    next_poll_at: Option<DateTime<Utc>>,
}

/// End of a step, one transaction, thread first
/// (T24-27): the row, the card and its event, and
/// the wake task+run when a generation ended.
async fn finish_poll(
    deps: &CloudAgentPollDeps,
    row: &CloudAgentRow,
    lease: &HeldLease,
    data: CloudAgentUpdate,
    abandoned: bool,
) -> PollResult<()> {
    let mut tx = deps.pool.begin().await?;
    let thread_found = rakazo_db::cloud_agents::lock_thread_touch(
        &mut tx,
        &row.thread_id,
        &row.space_id,
    )
    .await?;
    let message_id = row.message_id.clone().unwrap_or_default();
    let blocks = if thread_found && !message_id.is_empty() {
        rakazo_db::cloud_agents::read_card_blocks(
            &mut tx,
            deps.ring.as_ref(),
            &row.space_id,
            &row.thread_id,
            &message_id,
        )
        .await?
    } else {
        None
    };
    let member = rakazo_db::cloud_agents::member_exists(
        &mut tx,
        &row.space_id,
        &row.user_id,
    )
    .await?;
    let bot = rakazo_db::cloud_agents::bot_active_exists(
        &mut tx,
        &row.bot_id,
        &row.space_id,
    )
    .await?;
    let detached = abandoned || blocks.is_none() || !member || !bot;
    let status = data.status.clone().unwrap_or_else(|| row.status.clone());
    let terminal = status != "running";
    let cancel_requested = !terminal
        && (detached || data.cancel_requested == Some(true) || row.cancel_requested);
    let next_poll_at: Option<DateTime<Utc>> =
        if terminal { None } else { Some(Utc::now() + Duration::from_secs(5)) };
    assert_held(&mut tx, lease).await?;
    let mut update = data;
    update.cancel_requested = Some(cancel_requested);
    update.next_poll_at = Some(next_poll_at.map(|at| at.naive_utc()));
    update.error_count_set = Some(0);
    update.version_inc = true;
    let changed =
        rakazo_db::cloud_agents::update_fenced(&mut tx, &row.id, row.version, &update).await?;
    if changed == 0 {
        tx.rollback().await.ok();
        return Ok(());
    }
    let saved = rakazo_db::cloud_agents::find_by_id(&mut tx, &row.id)
        .await?
        .ok_or_else(|| PollError::Storage(rakazo_db::error::DbError::Message("cloud agent row lost".to_owned())))?;
    let mut finished = Finished {
        seq: None,
        wake_run_id: None,
        next_poll_at,
    };
    if blocks.is_some() && !detached {
        let next_block = block_json(&saved);
        let current = blocks.unwrap_or_default();
        let mut replaced = false;
        let next_blocks = match &current {
            Value::Array(list) => Value::Array(
                list.iter()
                    .map(|block| {
                        let matches = block.get("kind").and_then(Value::as_str) == Some("cloud_agent")
                            && block.get("agentId").and_then(Value::as_str) == Some(row.id.as_str())
                            && *block != next_block;
                        if matches {
                            replaced = true;
                            next_block.clone()
                        } else {
                            block.clone()
                        }
                    })
                    .collect(),
            ),
            other => other.clone(),
        };
        if replaced {
            rakazo_db::cloud_agents::write_card_blocks(
                &mut tx,
                deps.ring.as_ref(),
                &row.space_id,
                &row.thread_id,
                &message_id,
                &next_blocks,
            )
            .await?;
            let mut payload = Map::new();
            payload.insert("messageId".to_owned(), json!(message_id));
            if let Some(object) = next_block.as_object() {
                for (key, value) in object {
                    payload.insert(key.clone(), value.clone());
                }
            }
            let write = rakazo_db::run_history::RunWrite {
                run_id: "",
                space_id: &row.space_id,
                thread_id: &row.thread_id,
                bot_id: &row.bot_id,
                lease: None,
            };
            let event = rakazo_db::run_history::append_event_in(
                &mut tx,
                deps.ring.as_ref(),
                &write,
                "thread.cloud_agent",
                &Value::Object(payload),
            )
            .await
            .map_err(|error| match error {
                rakazo_db::run_history::HistoryError::Storage(inner) => PollError::Sqlx(inner),
                other => PollError::Storage(rakazo_db::error::DbError::Message(other.to_string())),
            })?;
            finished.seq = Some(event.seq);
        }
        if terminal && saved.wake_generation < saved.generation {
            let prompt = wake_prompt(&row.id, &status);
            let run_id = rakazo_db::cloud_agents::create_wake_run(
                &mut tx,
                deps.ring.as_ref(),
                &saved,
                &prompt,
            )
            .await?;
            rakazo_db::cloud_agents::set_wake_generation(
                &mut tx,
                &row.id,
                saved.generation,
            )
            .await?;
            finished.wake_run_id = Some(run_id);
        }
    }
    tx.commit().await?;
    if let Some(seq) = finished.seq {
        rakazo_db::run_history::notify_thread(&deps.pool, &row.thread_id, seq).await;
    }
    if let Some(wake_run_id) = &finished.wake_run_id {
        let job = Job {
            name: "run.continue".to_owned(),
            payload: json!({ "runId": wake_run_id }),
            queue_name: None,
            available_at: None,
            max_attempts: None,
            replace_key: Some(format!("run:{wake_run_id}")),
        };
        if let Err(error) = deps.queue.enqueue(&job).await {
            tracing::warn!(%error, run_id = %wake_run_id, "cloud agent wake enqueue failed");
        }
    }
    if let Some(next) = finished.next_poll_at {
        enqueue_poll(&deps.queue, &row.id, Some(next)).await;
    }
    Ok(())
}

/// How a reconcile step failed before its writes:
/// a provider answer the catch-all routes, or
/// storage trouble the queue retries.
enum Flow {
    Provider(CloudAgentError),
    Poll(PollError),
}

impl From<CloudAgentError> for Flow {
    fn from(error: CloudAgentError) -> Self {
        Flow::Provider(error)
    }
}

impl From<PollError> for Flow {
    fn from(error: PollError) -> Self {
        Flow::Poll(error)
    }
}

impl From<sqlx::Error> for Flow {
    fn from(error: sqlx::Error) -> Self {
        Flow::Poll(PollError::Sqlx(error))
    }
}

impl From<rakazo_db::error::DbError> for Flow {
    fn from(error: rakazo_db::error::DbError) -> Self {
        Flow::Poll(PollError::Storage(error))
    }
}

type FlowResult<T> = Result<T, Flow>;

fn clear_followup() -> CloudAgentUpdate {
    CloudAgentUpdate {
        followup: Some(None),
        followup_dispatched_at: Some(None),
        ..CloudAgentUpdate::default()
    }
}

async fn reconcile(
    deps: &CloudAgentPollDeps,
    row: &CloudAgentRow,
    lease: &HeldLease,
    provider: &dyn CloudAgentProvider,
) -> PollResult<()> {
    match reconcile_inner(deps, row, lease, provider).await {
        Ok(()) => Ok(()),
        Err(Flow::Poll(error)) => Err(error),
        Err(Flow::Provider(error)) => {
            if lease.lost() {
                return Err(PollError::Lease(LeaseError::Lost(row.id.clone())));
            }
            if let CloudAgentError::Rejected(reason) = error
                && reason != RejectReason::Invalid
            {
                // The remote agent or run is gone.
                // Polling it again can never succeed.
                let status = if row.cancel_requested && reason == RejectReason::NotFound {
                    "cancelled"
                } else {
                    rejected_status(reason)
                };
                let mut data = clear_followup();
                data.status = Some(status.to_owned());
                return finish_poll(deps, row, lease, data, false).await;
            }
            // Provider response bodies and secrets
            // never enter logs, cards, or context.
            if matches!(
                error,
                CloudAgentError::RetryLater { reason: RetryReason::Credential, .. }
            ) {
                tracing::warn!("cloud agent credential rejected; check the provider connection");
            } else {
                tracing::warn!("cloud agent operation deferred to reconciliation");
            }
            let after = match error {
                CloudAgentError::RetryLater { after, .. } => after,
                _ => None,
            };
            retry_poll(deps, row, lease, after, CloudAgentUpdate::default()).await
        }
    }
}

async fn reconcile_inner(
    deps: &CloudAgentPollDeps,
    row: &CloudAgentRow,
    lease: &HeldLease,
    provider: &dyn CloudAgentProvider,
) -> FlowResult<()> {
    let cx = call_context(row);
    let (card, member, bot) = {
        let mut conn = deps.pool.acquire().await?;
        let card = match &row.message_id {
            Some(message_id) if !message_id.is_empty() => {
                rakazo_db::cloud_agents::card_exists(&mut conn, message_id, &row.thread_id).await?
            }
            _ => false,
        };
        let member = rakazo_db::cloud_agents::member_exists(
            &mut conn,
            &row.space_id,
            &row.user_id,
        )
        .await?;
        let bot = rakazo_db::cloud_agents::bot_active_exists(
            &mut conn,
            &row.bot_id,
            &row.space_id,
        )
        .await?;
        (card, member, bot)
    };
    let abandoned = !card || !member || !bot;
    if (abandoned || row.cancel_requested)
        && row.remote_id.is_none()
        && !row.launch_dispatched
    {
        let data = CloudAgentUpdate {
            status: Some("cancelled".to_owned()),
            cancel_requested: Some(false),
            launch_request: Some(json!({})),
            ..CloudAgentUpdate::default()
        };
        finish_poll(deps, row, lease, data, abandoned).await?;
        return Ok(());
    }
    let Some(remote_id) = row.remote_id.clone() else {
        // A refused launch created nothing remote,
        // so a later cancel has nothing to stop.
        if row.status != "running" {
            finish_poll(deps, row, lease, CloudAgentUpdate::default(), abandoned).await?;
            return Ok(());
        }
        // Write dispatch intent before I/O; a crash
        // replays the same idempotent create.
        let marked = fenced(
            deps,
            row,
            lease,
            &CloudAgentUpdate {
                launch_dispatched: Some(true),
                ..CloudAgentUpdate::default()
            },
        )
        .await?;
        if marked == 0 {
            return Ok(());
        }
        let Some(request) = launch_request_of(row) else {
            retry_poll(deps, row, lease, None, CloudAgentUpdate::default()).await?;
            return Ok(());
        };
        match timed(provider.launch(&request, &cx)).await {
            Ok(snapshot) => {
                let mut data = snapshot_data(&snapshot);
                data.remote_id = Some(snapshot.id.clone());
                data.launch_request = Some(json!({}));
                data.cancel_requested = Some(abandoned || row.cancel_requested);
                finish_poll(deps, row, lease, data, abandoned).await?;
            }
            Err(CloudAgentError::Rejected(reason)) => {
                let data = CloudAgentUpdate {
                    status: Some(rejected_status(reason).to_owned()),
                    launch_request: Some(json!({})),
                    ..CloudAgentUpdate::default()
                };
                finish_poll(deps, row, lease, data, abandoned).await?;
            }
            Err(error) => {
                let after = match error {
                    CloudAgentError::RetryLater { after, .. } => after,
                    other => return Err(Flow::Provider(other)),
                };
                retry_poll(deps, row, lease, after, CloudAgentUpdate::default()).await?;
            }
        }
        return Ok(());
    };
    let dispatched_at = if row.followup.is_some() {
        row.followup_dispatched_at
    } else {
        None
    };
    // An ambiguous follow-up appears in the
    // newest-first run list once accepted. The
    // client abandons its request long before this
    // window ends, so a run that still has not
    // appeared was never accepted and can be resent.
    let unsent = dispatched_at.is_some_and(|at| {
        at + chrono::Duration::from_std(FOLLOWUP_SETTLE).unwrap_or_default()
            <= Utc::now().naive_utc()
    });
    if abandoned || row.cancel_requested {
        if row.followup.is_some() && dispatched_at.is_none() {
            let mut data = clear_followup();
            data.status = Some("cancelled".to_owned());
            data.cancel_requested = Some(false);
            finish_poll(deps, row, lease, data, abandoned).await?;
            return Ok(());
        }
        let snapshot = timed(provider.cancel(
            &remote_id,
            if dispatched_at.is_some() {
                None
            } else {
                row.latest_run_id.as_deref()
            },
            &cx,
        ))
        .await?;
        let pending =
            dispatched_at.is_some() && snapshot.latest_run_id == row.latest_run_id;
        if pending && !unsent {
            // An old terminal run cannot confirm
            // cancellation of a run that may still
            // appear.
            retry_poll(deps, row, lease, None, CloudAgentUpdate::default()).await?;
            return Ok(());
        }
        let mut data = if pending {
            CloudAgentUpdate {
                status: Some("cancelled".to_owned()),
                ..CloudAgentUpdate::default()
            }
        } else {
            snapshot_data(&snapshot)
        };
        data.cancel_requested =
            Some(!pending && snapshot.status == CloudAgentStatus::Running);
        data.followup = Some(None);
        data.followup_dispatched_at = Some(None);
        finish_poll(deps, row, lease, data, abandoned).await?;
        return Ok(());
    }
    if let Some(followup) = &row.followup {
        if let Some(_dispatched) = dispatched_at {
            // Follow-ups have no idempotency key:
            // resend only once the run list settled.
            let snapshot = timed(provider.get(&remote_id, None, &cx)).await?;
            if snapshot.latest_run_id == row.latest_run_id {
                let extra = if unsent { clear_followup() } else { CloudAgentUpdate::default() };
                retry_poll(deps, row, lease, None, extra).await?;
                return Ok(());
            }
            let mut data = snapshot_data(&snapshot);
            data.followup = Some(None);
            data.followup_dispatched_at = Some(None);
            finish_poll(deps, row, lease, data, abandoned).await?;
            return Ok(());
        }
        // The card stops polling once it finishes,
        // so a run started since then, as by a
        // person in the provider, is newer than the
        // run it knows. Recovery compares against
        // the newest run at send time.
        let baseline = timed(provider.get(&remote_id, None, &cx))
            .await?
            .latest_run_id
            .or_else(|| row.latest_run_id.clone());
        let marked = fenced(
            deps,
            row,
            lease,
            &CloudAgentUpdate {
                followup_dispatched_at: Some(Some(Utc::now().naive_utc())),
                latest_run_id: baseline.clone(),
                ..CloudAgentUpdate::default()
            },
        )
        .await?;
        if marked == 0 {
            return Ok(());
        }
        let Some(request) = followup_request_of(followup) else {
            retry_poll(
                deps,
                row,
                lease,
                None,
                CloudAgentUpdate {
                    followup_dispatched_at: Some(None),
                    ..CloudAgentUpdate::default()
                },
            )
            .await?;
            return Ok(());
        };
        match timed(provider.reply(&remote_id, &request, &cx)).await {
            Ok(snapshot)
                if snapshot.latest_run_id.is_some()
                    && snapshot.latest_run_id != baseline =>
            {
                let mut data = snapshot_data(&snapshot);
                data.followup = Some(None);
                data.followup_dispatched_at = Some(None);
                finish_poll(deps, row, lease, data, abandoned).await?;
            }
            Ok(_) => {
                // The reply did not name a new run:
                // unclear, retried without clearing
                // the dispatch mark.
                return Err(Flow::Provider(CloudAgentError::Unclear));
            }
            Err(CloudAgentError::RetryLater { after, .. }) => {
                // A refused request was never
                // accepted, so the next poll resends.
                retry_poll(
                    deps,
                    row,
                    lease,
                    after,
                    CloudAgentUpdate {
                        followup_dispatched_at: Some(None),
                        ..CloudAgentUpdate::default()
                    },
                )
                .await?;
            }
            Err(CloudAgentError::Rejected(reason)) => {
                let mut data = clear_followup();
                data.status = Some(rejected_status(reason).to_owned());
                finish_poll(deps, row, lease, data, abandoned).await?;
            }
            Err(other) => return Err(Flow::Provider(other)),
        }
        return Ok(());
    }
    // A specific run cannot regress to stale
    // agent-level metadata after a follow-up.
    let snapshot = timed(provider.get(&remote_id, row.latest_run_id.as_deref(), &cx)).await?;
    finish_poll(deps, row, lease, snapshot_data(&snapshot), abandoned).await?;
    Ok(())
}

/// Queue every due agent on a usable key (T24-29).
pub async fn reconcile_due(deps: &CloudAgentPollDeps) -> usize {
    let deployment = deps.deployment.as_ref().map(|connection| {
        (
            connection.key.as_str(),
            connection.space_id.as_deref(),
        )
    });
    let ids = match rakazo_db::cloud_agents::due_poll_ids(
        &deps.pool,
        deployment,
        deps.user_cloud_agents.is_some(),
    )
    .await
    {
        Ok(ids) => ids,
        Err(error) => {
            tracing::warn!(%error, "cloud agent reconcile scan failed");
            return 0;
        }
    };
    for id in &ids {
        enqueue_poll(&deps.queue, id, None).await;
    }
    ids.len()
}

/// The periodic reconcile pass beside the other
/// sweeps, never twice at once.
pub fn spawn_reconcile_loop(
    deps: Arc<CloudAgentPollDeps>,
    stopping: rakazo_adapters::types::AbortSignal,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while !stopping.is_aborted() {
            reconcile_due(&deps).await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !stopping.is_aborted() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    })
}

/// Whether a person's own environments count for
/// the key prefix (the reconcile OR clause).
pub fn user_prefix(provider_key: &str) -> bool {
    provider_key.starts_with(USER_CLOUD_AGENT_KEY_PREFIX)
}

