//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/wakeup.ts (`GraphileJobPublisher`, `InMemoryJobQueue`)
//! TS source: ~/projects/rakazo/apps/worker/src/index.ts (`WAKEUP_DRIVER` selection)
//!
//! Worker-facing queue over the Wave-3 twins: [`MemoryJobQueue`] for
//! `WAKEUP_DRIVER=memory` and [`PgJobQueue`] for graphile/default with a
//! database URL. Both share one claim/ack/nack surface with the same
//! 5-minute lease and owner fencing; the only difference is where the
//! rows live. The TS Graphile host (concurrency 4, reserved lanes) is
//! replaced by the Postgres lease queue landed in Wave 3 — job names
//! (`run.continue`) and payloads (`{"runId": ...}`, ids only) are
//! unchanged, so jobs written by either side dispatch identically.

use std::str::FromStr;
use std::sync::Arc;

use chrono::Utc;
use rakazo_db::{ClaimedJob, DbError, Job, MemoryJobQueue, PgJobQueue};

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error("database queue error: {0}")]
    Db(#[from] DbError),
    #[error("invalid DATABASE_URL: {0}")]
    InvalidUrl(String),
    #[error("run store error: {0}")]
    Store(String),
}

impl QueueError {
    pub fn from_store(error: crate::run_store::StoreError) -> Self {
        Self::Store(error.to_string())
    }
}

pub type QueueResult<T> = Result<T, QueueError>;

/// Connect a worker pool (`application_name: rakazo-worker`, pool from
/// `DB_POOL_MAX` with the TS worker default of 8). Shared by the job
/// queue and the Postgres run store so both ride one pool shape.
pub async fn connect_pool(url: &str, pool_max: u32) -> QueueResult<sqlx::PgPool> {
    let opts = sqlx::postgres::PgConnectOptions::from_str(url)
        .map_err(|e| QueueError::InvalidUrl(e.to_string()))?
        .application_name("rakazo-worker");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(pool_max)
        .min_connections(0)
        .acquire_timeout(std::time::Duration::from_secs(10))
        .idle_timeout(None)
        .connect_with(opts)
        .await
        .map_err(DbError::Sqlx)?;
    Ok(pool)
}

/// Connect the Postgres lease queue. Schema (`rakazo_jobs`) is
/// installed idempotently by the caller via [`PgJobQueue::migrate`]
/// on the boot path, as Graphile tables arrived via migration.
pub async fn connect_pg(url: &str, pool_max: u32) -> QueueResult<PgJobQueue> {
    Ok(PgJobQueue::new(connect_pool(url, pool_max).await?))
}

#[derive(Clone)]
pub enum WorkerQueue {
    Memory(Arc<MemoryJobQueue>),
    Pg(Arc<PgJobQueue>),
}

impl WorkerQueue {
    pub fn memory() -> Self {
        Self::Memory(Arc::new(MemoryJobQueue::new()))
    }

    pub fn pg(queue: PgJobQueue) -> Self {
        Self::Pg(Arc::new(queue))
    }

    pub fn is_memory(&self) -> bool {
        matches!(self, Self::Memory(_))
    }

    /// Rows held, for the memory backend (tests/diagnostics).
    pub fn memory_len(&self) -> Option<usize> {
        match self {
            Self::Memory(q) => Some(q.len()),
            Self::Pg(_) => None,
        }
    }

    pub async fn enqueue(&self, job: &Job) -> QueueResult<()> {
        match self {
            Self::Memory(q) => {
                q.enqueue(job.clone());
                Ok(())
            }
            Self::Pg(q) => Ok(q.enqueue(job).await?),
        }
    }

    /// Claim the next due job under the 5-minute lease. The memory twin
    /// takes the caller's clock; the Postgres twin reads `now()` in SQL.
    pub async fn claim(&self, worker: &str) -> QueueResult<Option<ClaimedJob>> {
        match self {
            Self::Memory(q) => Ok(q.claim(worker, None, Utc::now())),
            Self::Pg(q) => Ok(q.claim(worker, None).await?),
        }
    }

    /// Claim the next due job whose task is in `tasks` (`H11`):
    /// unsupported work is never claimed, so it stays queued for a
    /// capable worker instead of being dropped after claim.
    pub async fn claim_supported(
        &self,
        worker: &str,
        tasks: &[String],
    ) -> QueueResult<Option<ClaimedJob>> {
        match self {
            Self::Memory(q) => Ok(q.claim_supported(worker, None, Some(tasks), Utc::now())),
            Self::Pg(q) => Ok(q.claim_supported(worker, None, tasks).await?),
        }
    }

    pub async fn ack(&self, claimed: &ClaimedJob) -> QueueResult<bool> {
        match self {
            Self::Memory(q) => Ok(q.ack(claimed)),
            Self::Pg(q) => Ok(q.ack(claimed).await?),
        }
    }

    pub async fn nack(&self, claimed: &ClaimedJob, delay_secs: i64) -> QueueResult<bool> {
        match self {
            Self::Memory(q) => Ok(q.nack(claimed, delay_secs, Utc::now())),
            Self::Pg(q) => Ok(q.nack(claimed, delay_secs).await?),
        }
    }

    /// Hand the job back after a delay without using an attempt
    /// (TOOL-13 hold while a space is paused).
    pub async fn hold(&self, claimed: &ClaimedJob, delay_secs: i64) -> QueueResult<bool> {
        match self {
            Self::Memory(q) => Ok(q.hold(claimed, delay_secs, Utc::now())),
            Self::Pg(q) => Ok(q.hold(claimed, delay_secs).await?),
        }
    }

    /// Enqueue unless the key already has a queued row with
    /// attempts left (PAG-17 Q11 recovery keep-existing).
    pub async fn enqueue_keep_existing(
        &self,
        job: &Job,
        replace_locked_before: Option<chrono::DateTime<Utc>>,
    ) -> QueueResult<()> {
        match self {
            Self::Memory(q) => {
                q.enqueue_keep_existing(job.clone(), replace_locked_before);
                Ok(())
            }
            Self::Pg(q) => Ok(q.enqueue_keep_existing(job, replace_locked_before).await?),
        }
    }

    /// Renew the claim's lease (heartbeat). False = lease lost.
    pub async fn renew(&self, claimed: &ClaimedJob) -> QueueResult<bool> {
        match self {
            Self::Memory(q) => Ok(q.renew(claimed, Utc::now())),
            Self::Pg(q) => Ok(q.renew(claimed).await?),
        }
    }

    /// Cancel by replace key. False when no queued row matched.
    pub async fn cancel(&self, replace_key: &str) -> QueueResult<bool> {
        match self {
            Self::Memory(q) => Ok(q.cancel(replace_key)),
            Self::Pg(q) => Ok(q.cancel(replace_key).await?),
        }
    }

    /// The Postgres pool behind this queue, when PG-backed. Durable
    /// delivery services (messaging outbound) key off this.
    pub fn pool(&self) -> Option<sqlx::PgPool> {
        match self {
            Self::Pg(q) => Some(q.pool().clone()),
            Self::Memory(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str) -> Job {
        Job {
            name: name.into(),
            payload: serde_json::json!({"runId": "run-1"}),
            queue_name: None,
            available_at: None,
            max_attempts: None,
            replace_key: Some("run:run-1".into()),
        }
    }

    #[tokio::test]
    async fn memory_backend_roundtrips_enqueue_claim_ack() {
        let queue = WorkerQueue::memory();
        assert!(queue.is_memory());
        queue.enqueue(&job("run.continue")).await.unwrap();
        assert_eq!(queue.memory_len(), Some(1));
        let claimed = queue.claim("w1").await.unwrap().expect("due job");
        assert_eq!(claimed.name, "run.continue");
        assert_eq!(claimed.attempts, 1);
        assert!(queue.ack(&claimed).await.unwrap());
        assert_eq!(queue.memory_len(), Some(0));
        assert!(queue.claim("w1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn memory_backend_hold_gives_the_attempt_back() {
        // TOOL-13 T13-8: a job held while its space is paused is
        // put back without counting an attempt.
        let queue = WorkerQueue::memory();
        queue.enqueue(&job("media.poll")).await.unwrap();
        let claimed = queue.claim("w1").await.unwrap().unwrap();
        assert_eq!(claimed.attempts, 1);
        assert!(queue.hold(&claimed, 0).await.unwrap());
        let reclaimed = queue.claim("w1").await.unwrap().expect("due again at once");
        assert_eq!(reclaimed.attempts, 1, "the hold did not use an attempt");
    }

    #[tokio::test]
    async fn memory_backend_keep_existing_leaves_a_planned_job() {
        // PAG-17 Q11: a scheduled poll stays as planned.
        let queue = WorkerQueue::memory();
        let planned = Job {
            name: "media.poll".into(),
            payload: serde_json::json!({"jobId": "j1"}),
            queue_name: None,
            available_at: Some(Utc::now() + chrono::Duration::hours(1)),
            max_attempts: None,
            replace_key: Some("media.poll:j1".into()),
        };
        queue.enqueue(&planned).await.unwrap();
        let soon = Job {
            available_at: Some(Utc::now()),
            ..planned.clone()
        };
        queue
            .enqueue_keep_existing(&soon, Some(Utc::now() - chrono::Duration::minutes(10)))
            .await
            .unwrap();
        assert_eq!(queue.memory_len(), Some(1));
        assert!(
            queue.claim("w1").await.unwrap().is_none(),
            "the planned run_at stands, so nothing is due yet"
        );
    }

    #[tokio::test]
    async fn memory_backend_nack_reschedules() {
        let queue = WorkerQueue::memory();
        queue.enqueue(&job("run.continue")).await.unwrap();
        let claimed = queue.claim("w1").await.unwrap().unwrap();
        assert!(queue.nack(&claimed, 3_600).await.unwrap());
        assert!(
            queue.claim("w1").await.unwrap().is_none(),
            "nacked job is delayed an hour, not immediately claimable"
        );
    }
}
