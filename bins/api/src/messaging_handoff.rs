//! MSG-11: handing settling messages to their backup
//! jobs (TS `followQueuedJobs`, `handOffToJob`,
//! `dueByShutdown` and the shutdown in
//! `messaging-inbound.ts`, F5/F10/F12).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use tokio::sync::{Mutex, watch};

use rakazo_adapters::messaging_receive::SinkFailure;

use rakazo_adapters::messaging_twa::MessagingInboundMessage;

use rakazo_core::inbound_files::{
    SHUTDOWN_DOWNLOAD_GRACE, SHUTDOWN_HANDOFF_MARGIN, settle_job_key, settle_queue,
};

use rakazo_db::queue_order::{lock_queue_in, pending_until, release_followers_in};

use crate::messaging_direct::{MessagingDirectState, db_failure};
use crate::messaging_intake::{Arrival, Shutdown, settle_job, wall_now_ms};

/// Platform bot tokens for file downloads, by provider
/// and Slack installation when the event carries one.
impl MessagingDirectState {
    /// The sender's backup jobs still settling earlier
    /// messages, wherever those arrived: their next
    /// messages go after them (TS `followQueuedJobs`, F5).
    /// Returns whether the message has a job of its own.
    pub(crate) async fn follow_queued_jobs(
        &self,
        sender: &str,
        identity_id: &str,
        event: &MessagingInboundMessage,
    ) -> Result<bool, SinkFailure> {
        let (until, own) = pending_until(
            &self.pool,
            &settle_queue(identity_id),
            &settle_job_key(&event.provider, &event.handle),
        )
        .await
        .map_err(db_failure)?;
        if let Some(until) = until {
            self.intake
                .handed_off_note(sender, until.timestamp_millis())
                .await;
        }
        Ok(own)
    }

    /// The message's own job, left from an earlier
    /// delivery of it, ends; its followers are due.
    pub(crate) async fn end_own_job(
        &self,
        identity_id: &str,
        event: &MessagingInboundMessage,
    ) -> Result<(), SinkFailure> {
        let key = settle_job_key(&event.provider, &event.handle);
        let queue = settle_queue(identity_id);
        let mut tx = self.pool.begin().await.map_err(db_failure)?;
        lock_queue_in(&mut tx, &queue).await.map_err(db_failure)?;
        rakazo_db::PgJobQueue::cancel_in(&mut tx, &key)
            .await
            .map_err(db_failure)?;
        release_followers_in(&mut tx, &queue, Some(&key))
            .await
            .map_err(db_failure)?;
        tx.commit().await.map_err(db_failure)?;
        Ok(())
    }

    /// The message's backup job, already recorded,
    /// settles it instead of this process (TS
    /// `handOffToJob`): due after the sender's jobs still
    /// queued ahead of it, marked a follower while it
    /// waits, so the queue keeps the sent order.
    pub(crate) async fn hand_off_to_job(&self, arrival: &Arc<Arrival>) {
        let _writes = arrival.writes.lock().await;
        let Some(mut rec) = arrival.job.lock().await.clone() else {
            return;
        };
        let queue = settle_queue(&rec.payload.identity_id);
        let key = settle_job_key(&rec.payload.provider, &rec.payload.handle);
        let ahead = pending_until(&self.pool, &queue, &key).await.ok();
        // Without an answer, it keeps to what this process
        // last knew of the queue.
        let after = match &ahead {
            Some((until, _)) => until.map(|until| until.timestamp_millis()),
            None => self.intake.handed_off_get(&arrival.sender).await,
        };
        let now_ms = wall_now_ms();
        let due_ms = now_ms.max(after.map_or(0, |after| after + 1));
        self.intake.handed_off_note(&arrival.sender, due_ms).await;
        rec.due_ms = due_ms;
        rec.payload.follower = None;
        if due_ms > now_ms {
            rec.payload.follower = Some(true);
        }
        let job = settle_job(&rec.payload, due_ms);
        let written: Result<(), SinkFailure> = if rec.payload.follower == Some(true) {
            // Written together with a release of the
            // sender's queue, so jobs settled after they
            // were read cannot strand it at its late time.
            let mut outcome = Err(SinkFailure("hand-off transaction failed".into()));
            if let Ok(mut tx) = self.pool.begin().await {
                let step = async {
                    lock_queue_in(&mut tx, &queue).await.map_err(db_failure)?;
                    rakazo_db::PgJobQueue::enqueue_in(&mut tx, &job)
                        .await
                        .map_err(db_failure)?;
                    release_followers_in(&mut tx, &queue, None)
                        .await
                        .map_err(db_failure)?;
                    tx.commit().await.map_err(db_failure)
                };
                outcome = step.await;
            }
            outcome
        } else {
            self.jobs.enqueue(&job).await.map_err(db_failure)
        };
        if let Err(error) = written {
            tracing::warn!(%error, "hand an inbound message to its backup job");
        }
        *arrival.job.lock().await = Some(rec);
    }

    /// During a shutdown's grace: the message's job is
    /// due by the end of it, after the sender's jobs
    /// before it (TS `dueByShutdown`, F12). A job due
    /// sooner, or waiting for the jobs ahead of it and
    /// already marked, keeps its time.
    pub(crate) async fn due_by_shutdown(&self, shutdown: &Arc<Shutdown>, arrival: &Arc<Arrival>) {
        let Some(rec) = arrival.job.lock().await.clone() else {
            return;
        };
        if arrival.delivering.load(Ordering::SeqCst) {
            return;
        }
        let known = shutdown.last.lock().await.get(&arrival.sender).copied();
        let after = match known {
            Some(last) => Some(last),
            None => self.intake.handed_off_get(&arrival.sender).await,
        };
        let due_ms = shutdown.due_by_ms.max(after.map_or(0, |after| after + 1));
        if rec.due_ms <= due_ms {
            let mut last = shutdown.last.lock().await;
            let entry = last.entry(arrival.sender.clone()).or_insert(0);
            *entry = (*entry).max(after.unwrap_or(rec.due_ms)).max(rec.due_ms);
            return;
        }
        if rec.payload.follower == Some(true) {
            let mut last = shutdown.last.lock().await;
            let entry = last.entry(arrival.sender.clone()).or_insert(0);
            *entry = (*entry).max(after.unwrap_or(rec.due_ms)).max(rec.due_ms);
            return;
        }
        shutdown
            .last
            .lock()
            .await
            .insert(arrival.sender.clone(), due_ms);
        let _writes = arrival.writes.lock().await;
        let Some(mut current) = arrival.job.lock().await.clone() else {
            return;
        };
        current.payload.follower = None;
        current.due_ms = due_ms;
        // No follower, so no release goes with it either.
        if let Err(error) = self
            .jobs
            .enqueue(&settle_job(&current.payload, due_ms))
            .await
        {
            tracing::warn!(%error, "make an inbound message's backup job due soon");
            let _ = error;
        }
        *arrival.job.lock().await = Some(current);
    }

    /// The start of a shutdown, once: from now on new
    /// file messages are refused, text goes to its job,
    /// and unfinished messages' jobs become due just past
    /// the grace (TS `beginShutdown`, F12).
    pub(crate) async fn begin_shutdown(self: &Arc<Self>) -> Arc<Shutdown> {
        if let Some(existing) = self.intake.shutdown.lock().await.clone() {
            return existing;
        }
        let now = Instant::now();
        let shutdown = Arc::new(Shutdown {
            arrivals: self.intake.pending_snapshot().await,
            grace_ends: now + SHUTDOWN_DOWNLOAD_GRACE,
            due_by_ms: wall_now_ms()
                + (SHUTDOWN_DOWNLOAD_GRACE + SHUTDOWN_HANDOFF_MARGIN).as_millis() as i64,
            last: Mutex::new(HashMap::new()),
            recorded_tx: watch::channel(false).0,
        });
        self.intake.closing.store(true, Ordering::SeqCst);
        *self.intake.shutdown.lock().await = Some(Arc::clone(&shutdown));
        *self.intake.handing_off.lock().await = Some(Arc::clone(&shutdown));
        let state = Arc::clone(self);
        let recorded = Arc::clone(&shutdown);
        tokio::spawn(async move {
            for arrival in &recorded.arrivals {
                state.due_by_shutdown(&recorded, arrival).await;
            }
            recorded.recorded_tx.send_modify(|done| *done = true);
        });
        shutdown
    }

    /// `prepareHandOff`: nothing more is posted here,
    /// and every settling message's job is due just past
    /// the grace, even if the process is killed next.
    pub async fn prepare_hand_off(self: &Arc<Self>) {
        let shutdown = self.begin_shutdown().await;
        let mut rx = shutdown.recorded_tx.subscribe();
        let _ = rx.wait_for(|done| *done).await;
    }

    /// `handOffPending`: downloads still running get
    /// what is left of the grace; then every remaining
    /// job is due now, in order (F12).
    pub async fn hand_off_pending(self: &Arc<Self>) {
        let shutdown = self.begin_shutdown().await;
        let mut rx = shutdown.recorded_tx.subscribe();
        let _ = rx.wait_for(|done| *done).await;
        let settling = shutdown.arrivals.clone();
        let grace = async {
            for arrival in &settling {
                if arrival.delivering.load(Ordering::SeqCst) {
                    arrival.wait_turn_done().await;
                } else if let Some(slot) = arrival.media_slot().await {
                    let _ = slot.wait().await;
                }
            }
        };
        let remaining = shutdown
            .grace_ends
            .saturating_duration_since(Instant::now());
        let _ = tokio::time::timeout(remaining, grace).await;
        *self.intake.handing_off.lock().await = None;
        for arrival in &shutdown.arrivals {
            if !arrival.delivering.load(Ordering::SeqCst) {
                self.hand_off_to_job(arrival).await;
            }
        }
    }
}
