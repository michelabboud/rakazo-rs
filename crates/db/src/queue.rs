//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/wakeup.ts
//! TS source: ~/projects/rakazo/packages/db/src/database/database-access.ts
//!
//! Postgres lease job queue replacing Graphile Worker (`WAKEUP_DRIVER=graphile`):
//! `jobs` table, `FOR UPDATE SKIP LOCKED` claim, 5-minute lease. Mirrors the
//! enqueue/claim/ack semantics of GraphileJobPublisher/GraphileJobWorkerHost
//! in wakeup.ts: named queues, replace-by-key (`jobKey`/`replaceKey`),
//! `run_at` availability, attempts vs `max_attempts` (default 25), and retry
//! by pushing `run_at` forward. Schema installed as the migration role; the
//! runtime role gets grants + permissive policy like `grantJobQueue` in
//! database-access.ts (policy name `rakazo_app_queue`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::error::Result;

/// Default lease (visibility timeout): 5 minutes.
pub const LEASE_SECS: i64 = 300;
/// Graphile default attempts cap when a job sets none (in-memory twin agrees).
pub const DEFAULT_MAX_ATTEMPTS: i32 = 25;
/// JOB_QUEUE_POLICY from database-access.ts.
pub const JOB_QUEUE_POLICY: &str = "rakazo_app_queue";

/// Table DDL for the lease queue. Installed by the migration role.
pub const CREATE_JOBS_TABLE_SQL: &str = "\
CREATE TABLE IF NOT EXISTS public.rakazo_jobs (\
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, \
  task text NOT NULL, \
  payload jsonb NOT NULL DEFAULT '{}'::jsonb, \
  queue_name text, \
  run_at timestamptz NOT NULL DEFAULT now(), \
  attempts int NOT NULL DEFAULT 0, \
  max_attempts int NOT NULL DEFAULT 25, \
  key text UNIQUE, \
  priority int NOT NULL DEFAULT 0, \
  locked_at timestamptz, \
  locked_by text, \
  created_at timestamptz NOT NULL DEFAULT now(), \
  updated_at timestamptz NOT NULL DEFAULT now()\
); \
CREATE INDEX IF NOT EXISTS rakazo_jobs_claim_idx ON public.rakazo_jobs (run_at, priority, id) \
  WHERE locked_at IS NULL;";

/// Grants + permissive RLS policy for the runtime role (grantJobQueue twin).
pub const GRANT_JOB_QUEUE_SQL: &str = "\
GRANT SELECT, INSERT, UPDATE, DELETE ON public.rakazo_jobs TO rakazo_app; \
GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA public TO rakazo_app; \
ALTER TABLE public.rakazo_jobs ENABLE ROW LEVEL SECURITY; \
DROP POLICY IF EXISTS rakazo_app_queue ON public.rakazo_jobs; \
CREATE POLICY rakazo_app_queue ON public.rakazo_jobs FOR ALL TO rakazo_app USING (true) WITH CHECK (true);";

/// Claim one due job: oldest `run_at`, then priority, then id; skips locked
/// rows and reclaims leases older than the 5-minute lease. Attempts increment
/// on claim, as Graphile does.
pub const CLAIM_JOB_SQL: &str = "\
UPDATE public.rakazo_jobs AS j \
SET locked_at = now(), locked_by = $1, attempts = j.attempts + 1, updated_at = now() \
WHERE j.id = (\
  SELECT id FROM public.rakazo_jobs \
  WHERE run_at <= now() AND attempts < max_attempts \
    AND (queue_name IS NULL OR queue_name = $2) \
    AND ($4::text[] IS NULL OR task = ANY($4::text[])) \
    AND (locked_at IS NULL OR locked_at < now() - ($3 || ' seconds')::interval) \
  ORDER BY run_at, priority, id \
  FOR UPDATE SKIP LOCKED \
  LIMIT 1\
) RETURNING j.id, j.task, j.payload, j.queue_name, j.run_at, j.attempts, j.max_attempts, j.key";

/// Enqueue with Graphile replace-key semantics: an existing keyed row is
/// reset (attempts/run_at/payload replaced), never duplicated — except a
/// row under a live claim, whose lease an identical wake must never clear
/// (the wake coalesces into the claimed row instead).
pub const ENQUEUE_JOB_SQL: &str = "\
INSERT INTO public.rakazo_jobs (task, payload, queue_name, run_at, max_attempts, key) \
VALUES ($1, $2, $3, COALESCE($4, now()), COALESCE($5, 25), $6) \
ON CONFLICT (key) DO UPDATE SET \
  task = EXCLUDED.task, payload = EXCLUDED.payload, queue_name = EXCLUDED.queue_name, \
  run_at = EXCLUDED.run_at, max_attempts = EXCLUDED.max_attempts, \
  attempts = 0, locked_at = NULL, locked_by = NULL, updated_at = now() \
WHERE public.rakazo_jobs.key IS NOT NULL AND public.rakazo_jobs.locked_by IS NULL";

/// Ack: delete only when the claimant still owns the lease (owner fence).
pub const ACK_JOB_SQL: &str = "DELETE FROM public.rakazo_jobs WHERE id = $1 AND locked_by = $2";
/// Release an expired/dead-worker lease back to the queue.
pub const EXPIRE_LEASES_SQL: &str = "\
UPDATE public.rakazo_jobs SET locked_at = NULL, locked_by = NULL, updated_at = now() \
WHERE locked_at IS NOT NULL AND locked_at < now() - ($1 || ' seconds')::interval";
/// Nack: unlock and delay; attempts already counted at claim time.
pub const NACK_JOB_SQL: &str = "\
UPDATE public.rakazo_jobs \
SET locked_at = NULL, locked_by = NULL, run_at = GREATEST(run_at, now() + ($3 || ' seconds')::interval), updated_at = now() \
WHERE id = $1 AND locked_by = $2";
/// Renew a live lease (owner-fenced, unexpired only): a heartbeat keeps
/// `locked_at` fresh so a long handler is never reclaimed mid-flight.
pub const RENEW_JOB_SQL: &str = "\
UPDATE public.rakazo_jobs \
SET locked_at = now(), updated_at = now() \
WHERE id = $1 AND locked_by = $2 AND locked_at > now() - ($3 || ' seconds')::interval";
/// Cancel by replace key (Graphile remove_job twin).
pub const CANCEL_JOB_SQL: &str = "DELETE FROM public.rakazo_jobs WHERE key = $1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    /// Graphile task identifier (e.g. `run.continue`).
    pub name: String,
    /// Wrapped job payload (ids only), as `wrapJobPayload` stores it.
    pub payload: serde_json::Value,
    pub queue_name: Option<String>,
    /// Earliest run time; None = now.
    pub available_at: Option<DateTime<Utc>>,
    pub max_attempts: Option<i32>,
    /// Replace key (`jobKey`): enqueue replaces any row with this key.
    pub replace_key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ClaimedJob {
    pub id: i64,
    pub name: String,
    pub payload: serde_json::Value,
    pub queue_name: Option<String>,
    pub attempts: i32,
    pub max_attempts: i32,
    pub replace_key: Option<String>,
    /// The worker that owns this claim; ack/nack must present it.
    pub locked_by: String,
}

/// Postgres lease queue over a [`PgPool`] (the app pool).
pub struct PgJobQueue {
    pool: PgPool,
}

impl PgJobQueue {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Install the queue schema (migration role). Idempotent.
    pub async fn migrate(&self) -> Result<()> {
        sqlx::raw_sql(CREATE_JOBS_TABLE_SQL)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn enqueue(&self, job: &Job) -> Result<()> {
        sqlx::query(ENQUEUE_JOB_SQL)
            .bind(&job.name)
            .bind(&job.payload)
            .bind(&job.queue_name)
            .bind(job.available_at)
            .bind(job.max_attempts)
            .bind(&job.replace_key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Claim next due job for `worker`, optionally restricted to `queue`.
    /// Returns None when the queue is empty. Lease expiry is `LEASE_SECS`.
    pub async fn claim(&self, worker: &str, queue: Option<&str>) -> Result<Option<ClaimedJob>> {
        self.claim_inner(worker, queue, LEASE_SECS, None).await
    }

    /// Claim the next due job whose task is in `tasks` (review H11):
    /// unsupported work stays queued for a capable worker instead of
    /// being claimed and dropped. An empty task list claims nothing.
    pub async fn claim_supported(
        &self,
        worker: &str,
        queue: Option<&str>,
        tasks: &[String],
    ) -> Result<Option<ClaimedJob>> {
        if tasks.is_empty() {
            return Ok(None);
        }
        self.claim_inner(worker, queue, LEASE_SECS, Some(tasks.to_vec()))
            .await
    }

    pub(crate) async fn claim_inner(
        &self,
        worker: &str,
        queue: Option<&str>,
        lease_secs: i64,
        tasks: Option<Vec<String>>,
    ) -> Result<Option<ClaimedJob>> {
        let row = sqlx::query(CLAIM_JOB_SQL)
            .bind(worker)
            .bind(queue)
            .bind(lease_secs.to_string())
            .bind(tasks)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| {
            use sqlx::Row;
            ClaimedJob {
                id: r.get("id"),
                name: r.get("task"),
                payload: r.get("payload"),
                queue_name: r.get("queue_name"),
                attempts: r.get("attempts"),
                max_attempts: r.get("max_attempts"),
                replace_key: r.get("key"),
                locked_by: worker.to_string(),
            }
        }))
    }

    /// Delete the job when this worker still owns its lease.
    pub async fn ack(&self, claimed: &ClaimedJob) -> Result<bool> {
        let done = sqlx::query(ACK_JOB_SQL)
            .bind(claimed.id)
            .bind(&claimed.locked_by)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Unlock and retry after `delay_secs` (caller's backoff, as Graphile's).
    pub async fn nack(&self, claimed: &ClaimedJob, delay_secs: i64) -> Result<bool> {
        let done = sqlx::query(NACK_JOB_SQL)
            .bind(claimed.id)
            .bind(&claimed.locked_by)
            .bind(delay_secs.to_string())
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Renew the caller's lease while it is still live and owned.
    /// False means the lease was lost (expired or taken over).
    pub async fn renew(&self, claimed: &ClaimedJob) -> Result<bool> {
        let done = sqlx::query(RENEW_JOB_SQL)
            .bind(claimed.id)
            .bind(&claimed.locked_by)
            .bind(LEASE_SECS.to_string())
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Free leases older than 5 minutes (worker died mid-job). Returns count.
    pub async fn expire_leases(&self) -> Result<u64> {
        let done = sqlx::query(EXPIRE_LEASES_SQL)
            .bind(LEASE_SECS.to_string())
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected())
    }

    pub async fn cancel(&self, replace_key: &str) -> Result<bool> {
        let done = sqlx::query(CANCEL_JOB_SQL)
            .bind(replace_key)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ddl_has_identity_key_and_unique_replace_key() {
        assert!(CREATE_JOBS_TABLE_SQL.contains("GENERATED ALWAYS AS IDENTITY"));
        assert!(CREATE_JOBS_TABLE_SQL.contains("key text UNIQUE"));
        assert!(CREATE_JOBS_TABLE_SQL.contains("rakazo_jobs_claim_idx"));
    }
    #[test]
    fn claim_uses_skip_locked_and_lease() {
        assert!(CLAIM_JOB_SQL.contains("FOR UPDATE SKIP LOCKED"));
        assert!(CLAIM_JOB_SQL.contains("attempts < max_attempts"));
        assert!(CLAIM_JOB_SQL.contains("locked_at < now()"));
        assert_eq!(LEASE_SECS, 300);
    }
    #[test]
    fn claim_filters_by_supported_task_before_ordering() {
        assert!(CLAIM_JOB_SQL.contains("task = ANY($4::text[])"));
    }
    #[test]
    fn ack_is_owner_fenced() {
        assert!(ACK_JOB_SQL.contains("locked_by = $2"));
        assert!(ENQUEUE_JOB_SQL.contains("ON CONFLICT (key) DO UPDATE"));
        assert!(GRANT_JOB_QUEUE_SQL.contains(JOB_QUEUE_POLICY));
    }
    #[test]
    fn renew_is_owner_fenced_and_enqueue_never_clears_a_live_claim() {
        assert!(RENEW_JOB_SQL.contains("locked_by = $2"));
        assert!(RENEW_JOB_SQL.contains("locked_at > now()"));
        assert!(ENQUEUE_JOB_SQL.contains("locked_by IS NULL"));
    }
}
