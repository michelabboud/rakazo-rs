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

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::messaging_delivery::port::RestChatSender;
use chrono::{DateTime, Utc};
use rakazo_adapters::messaging_send::PlatformSender;

pub use rakazo_adapters::messaging_registry::provider_of_thread_id;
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
    /// Production construction over the MSG-5 platform sender
    /// (registry-resolved credentials) and local artifacts.
    pub fn new(
        repo: MessagingOutboundRepository,
        sender: Arc<PlatformSender>,
        ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    ) -> Self {
        let sender = Arc::new(RestChatSender::new(sender));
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
pub const MESSAGING_PROGRESS_TASK: &str = "messaging.progress";
pub const MESSAGING_DELIVER_TASK: &str = "messaging.deliver";

mod asks;
mod group;
mod mirror;
mod run_source;
mod team;

pub use mirror::{
    PageLinkRenderer, messaging_deliver_handler, messaging_progress_handler,
    messaging_reply_handler, page_links_as_titles, reply_job_key,
};
pub use port::{
    Attachment, ChatSendError, ChatSender, ProviderCapabilities, SendRequest, SentMessage,
};

#[cfg(test)]
mod tests;
