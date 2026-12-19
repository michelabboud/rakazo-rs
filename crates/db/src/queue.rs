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
use sqlx::postgres::PgArguments;
use sqlx::query::Query;
use sqlx::{Acquire, PgConnection, PgPool, Postgres, Row, Transaction};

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

const CREATE_NAMED_LEASE_INDEX_SQL: &str = "\
CREATE INDEX IF NOT EXISTS rakazo_jobs_named_lease_idx ON public.rakazo_jobs (queue_name, locked_at) \
  WHERE queue_name IS NOT NULL AND locked_at IS NOT NULL";

/// Grants + permissive RLS policy for the runtime role (grantJobQueue twin).
pub const GRANT_JOB_QUEUE_SQL: &str = "\
GRANT SELECT, INSERT, UPDATE, DELETE ON public.rakazo_jobs TO rakazo_app; \
GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA public TO rakazo_app; \
ALTER TABLE public.rakazo_jobs ENABLE ROW LEVEL SECURITY; \
DROP POLICY IF EXISTS rakazo_app_queue ON public.rakazo_jobs; \
CREATE POLICY rakazo_app_queue ON public.rakazo_jobs FOR ALL TO rakazo_app USING (true) WITH CHECK (true);";

/// Select and row-lock a due job in claim order. `PgJobQueue` serializes
/// named claims before a second statement grants the lease.
pub const CLAIM_JOB_SQL: &str = "\
SELECT j.id, j.queue_name FROM public.rakazo_jobs AS j \
WHERE j.run_at <= now() AND j.attempts < max_attempts \
  AND ($2::text IS NULL OR j.queue_name IS NULL OR j.queue_name = $2) \
  AND ($4::text[] IS NULL OR j.task = ANY($4::text[])) \
  AND (j.locked_at IS NULL OR j.locked_at <= now() - ($3 || ' seconds')::interval) \
  AND (j.queue_name IS NULL OR (\
    j.queue_name <> ALL($1::text[]) AND NOT EXISTS (\
      SELECT 1 FROM public.rakazo_jobs AS active \
      WHERE active.queue_name = j.queue_name \
        AND active.locked_at > now() - ($3 || ' seconds')::interval\
    )\
  )) \
ORDER BY j.run_at, j.priority, j.id \
FOR UPDATE SKIP LOCKED \
LIMIT 1";

const START_JOB_LEASE_SQL: &str = "\
UPDATE public.rakazo_jobs AS j \
SET locked_at = statement_timestamp(), locked_by = $2, attempts = j.attempts + 1, \
    updated_at = statement_timestamp() \
WHERE j.id = $1 AND NOT EXISTS (\
  SELECT 1 FROM public.rakazo_jobs AS active \
  WHERE active.queue_name = j.queue_name AND active.id <> j.id \
    AND active.locked_at > statement_timestamp() - ($3 || ' seconds')::interval\
) RETURNING j.task, j.payload, j.attempts, j.max_attempts, j.key";

const BEGIN_READ_COMMITTED: &str = "BEGIN ISOLATION LEVEL READ COMMITTED";
const TRY_LOCK_QUEUE_SQL: &str =
    "SELECT pg_try_advisory_xact_lock(hashtextextended('rakazo:job-queue:' || $1::text, 0))";
pub(crate) const LOCK_QUEUE_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('rakazo:job-queue:' || $1::text, 0))";

/// Enqueue with Graphile replace-key semantics: an existing keyed row is
/// reset (attempts/run_at/payload replaced), never duplicated — except a
/// row under a live claim, whose lease an identical wake must never clear
/// (the wake coalesces into the claimed row instead). The same SQL
/// enqueues a scheduled occurrence in its run-creation transaction.
pub const ENQUEUE_JOB_SQL: &str = "\
INSERT INTO public.rakazo_jobs (task, payload, queue_name, run_at, max_attempts, key) \
VALUES ($1, $2, $3, COALESCE($4, now()), COALESCE($5, 25), $6) \
ON CONFLICT (key) DO UPDATE SET \
  task = EXCLUDED.task, payload = EXCLUDED.payload, queue_name = EXCLUDED.queue_name, \
  run_at = EXCLUDED.run_at, max_attempts = EXCLUDED.max_attempts, \
  attempts = 0, locked_at = NULL, locked_by = NULL, updated_at = now() \
WHERE public.rakazo_jobs.key IS NOT NULL AND public.rakazo_jobs.locked_by IS NULL";

const ENQUEUE_AFTER_CLAIM_SQL: &str = "\
INSERT INTO public.rakazo_jobs (task, payload, queue_name, run_at, max_attempts, key) \
VALUES ($1, $2, $3, COALESCE($4, statement_timestamp()), COALESCE($5, $7), $6) \
ON CONFLICT (key) DO UPDATE SET \
  task = EXCLUDED.task, payload = EXCLUDED.payload, queue_name = EXCLUDED.queue_name, \
  run_at = EXCLUDED.run_at, max_attempts = EXCLUDED.max_attempts, \
  attempts = 0, locked_at = NULL, locked_by = NULL, updated_at = statement_timestamp() \
WHERE public.rakazo_jobs.locked_at IS NULL \
   OR public.rakazo_jobs.locked_at <= clock_timestamp() - ($8 || ' seconds')::interval \
RETURNING id";

// Let the current claim finish, with retries reserved for its keyed successor.
const DETACH_JOB_KEY_SQL: &str =
    "UPDATE public.rakazo_jobs SET key = NULL, attempts = max_attempts WHERE key = $1";

/// Ack: delete only when the claimant still owns the lease (owner fence).
pub const ACK_JOB_SQL: &str = "DELETE FROM public.rakazo_jobs WHERE id = $1 AND locked_by = $2";
/// Release an expired/dead-worker lease back to the queue.
pub const EXPIRE_LEASES_SQL: &str = "\
UPDATE public.rakazo_jobs SET locked_at = NULL, locked_by = NULL, updated_at = now() \
WHERE locked_at IS NOT NULL AND locked_at <= now() - ($1 || ' seconds')::interval";
/// Nack: unlock and delay; attempts already counted at claim time.
pub const NACK_JOB_SQL: &str = "\
UPDATE public.rakazo_jobs \
SET locked_at = NULL, locked_by = NULL, run_at = GREATEST(run_at, now() + ($3 || ' seconds')::interval), updated_at = now() \
WHERE id = $1 AND locked_by = $2";
/// Hold (TOOL-13 T13-8): unlock and delay like a nack, but the
/// claim's attempt is given back, so waiting out a paused space
/// never uses an attempt up.
pub const HOLD_JOB_SQL: &str = "\
UPDATE public.rakazo_jobs \
SET locked_at = NULL, locked_by = NULL, attempts = GREATEST(attempts - 1, 0), \
    run_at = GREATEST(run_at, now() + ($3 || ' seconds')::interval), updated_at = now() \
WHERE id = $1 AND locked_by = $2";
/// Keep-existing insert (Graphile `keepExisting`): a keyed row that
/// is already queued stays exactly as scheduled.
pub const ENQUEUE_KEEP_EXISTING_SQL: &str = "\
INSERT INTO public.rakazo_jobs (task, payload, queue_name, run_at, max_attempts, key) \
VALUES ($1, $2, $3, COALESCE($4, now()), COALESCE($5, 25), $6) \
ON CONFLICT (key) DO NOTHING";
/// Replace a keyed row only when it is abandoned: locked before
/// the cutoff, or queued with its attempts exhausted (Graphile
/// `replaceLockedBefore` plus the exhausted case, PAG-17 Q11).
pub const REPLACE_STALE_JOB_SQL: &str = "\
UPDATE public.rakazo_jobs SET \
  task = $1, payload = $2, queue_name = $3, run_at = COALESCE($4, now()), \
  max_attempts = COALESCE($5, 25), attempts = 0, locked_at = NULL, locked_by = NULL, \
  updated_at = now() \
WHERE key = $6 AND key IS NOT NULL AND (\
  (locked_at IS NOT NULL AND locked_at < $7) \
  OR (locked_by IS NULL AND attempts >= max_attempts))";
/// Renew a live lease (owner-fenced, unexpired only): a heartbeat keeps
/// `locked_at` fresh so a long handler is never reclaimed mid-flight.
pub const RENEW_JOB_SQL: &str = "\
UPDATE public.rakazo_jobs \
SET locked_at = statement_timestamp(), updated_at = statement_timestamp() \
WHERE id = $1 AND locked_by = $2 AND queue_name IS NOT DISTINCT FROM $4 \
  AND locked_at > statement_timestamp() - ($3 || ' seconds')::interval";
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

fn enqueue_query(sql: &'static str, job: &Job) -> Query<'static, Postgres, PgArguments> {
    sqlx::query(sql)
        .bind(&job.name)
        .bind(&job.payload)
        .bind(&job.queue_name)
        .bind(job.available_at)
        .bind(job.max_attempts)
        .bind(&job.replace_key)
}

async fn enqueue_after_claim_on(conn: &mut PgConnection, job: &Job) -> Result<()> {
    let attempt = || {
        enqueue_query(ENQUEUE_AFTER_CLAIM_SQL, job)
            .bind(DEFAULT_MAX_ATTEMPTS)
            .bind(LEASE_SECS.to_string())
    };
    let inserted = attempt().fetch_optional(&mut *conn).await?;
    if inserted.is_none() {
        // Even a conflict the upsert skipped holds the row lock to transaction end.
        let detached = sqlx::query(DETACH_JOB_KEY_SQL)
            .bind(&job.replace_key)
            .execute(&mut *conn)
            .await?;
        if detached.rows_affected() != 1 {
            return Err(sqlx::Error::RowNotFound.into());
        }
        attempt().fetch_one(conn).await?;
    }
    Ok(())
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
        sqlx::query(CREATE_NAMED_LEASE_INDEX_SQL)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn enqueue(&self, job: &Job) -> Result<()> {
        enqueue_query(ENQUEUE_JOB_SQL, job)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Enqueue on a bare connection (the caller's
    /// transaction through its connection handle).
    pub async fn enqueue_on(conn: &mut PgConnection, job: &Job) -> Result<()> {
        enqueue_query(ENQUEUE_JOB_SQL, job)
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    /// Publish a wake in the transaction that makes its run visible.
    pub async fn enqueue_in(tx: &mut Transaction<'_, Postgres>, job: &Job) -> Result<()> {
        enqueue_query(ENQUEUE_JOB_SQL, job)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    /// Keep one queued successor even when a worker already holds the key.
    pub async fn enqueue_after_claim(&self, job: &Job) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        enqueue_after_claim_on(&mut tx, job).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Enqueue with the caller's transaction. A savepoint keeps both steps
    /// together even if the caller cancels this operation.
    pub async fn enqueue_after_claim_in(
        tx: &mut Transaction<'_, Postgres>,
        job: &Job,
    ) -> Result<()> {
        let mut savepoint = tx.begin().await?;
        enqueue_after_claim_on(&mut savepoint, job).await?;
        savepoint.commit().await?;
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
        let lease = lease_secs.to_string();
        let mut skipped = Vec::<String>::new();
        loop {
            let mut tx = self.pool.begin_with(BEGIN_READ_COMMITTED).await?;
            let candidate = sqlx::query_as::<_, (i64, Option<String>)>(CLAIM_JOB_SQL)
                .bind(&skipped)
                .bind(queue)
                .bind(&lease)
                .bind(tasks.as_deref())
                .fetch_optional(&mut *tx)
                .await?;
            let Some((id, queue_name)) = candidate else {
                tx.commit().await?;
                return Ok(None);
            };
            if let Some(name) = &queue_name
                && !sqlx::query_scalar::<_, bool>(TRY_LOCK_QUEUE_SQL)
                    .bind(name)
                    .fetch_one(&mut *tx)
                    .await?
            {
                skipped.push(name.clone());
                tx.rollback().await?;
                continue;
            }

            // The candidate read could predate another worker's commit.
            let row = sqlx::query(START_JOB_LEASE_SQL)
                .bind(id)
                .bind(worker)
                .bind(&lease)
                .fetch_optional(&mut *tx)
                .await?;
            let Some(r) = row else {
                skipped.push(queue_name.ok_or(sqlx::Error::RowNotFound)?);
                tx.rollback().await?;
                continue;
            };
            let claimed = ClaimedJob {
                id,
                name: r.try_get("task")?,
                payload: r.try_get("payload")?,
                queue_name,
                attempts: r.try_get("attempts")?,
                max_attempts: r.try_get("max_attempts")?,
                replace_key: r.try_get("key")?,
                locked_by: worker.to_string(),
            };
            tx.commit().await?;
            return Ok(Some(claimed));
        }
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

    /// Hand the job back after `delay_secs` without using an
    /// attempt (TOOL-13: a job held while its space is paused).
    pub async fn hold(&self, claimed: &ClaimedJob, delay_secs: i64) -> Result<bool> {
        let done = sqlx::query(HOLD_JOB_SQL)
            .bind(claimed.id)
            .bind(&claimed.locked_by)
            .bind(delay_secs.to_string())
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Enqueue unless the key already has a queued row (Graphile
    /// `keepExisting`): a scheduled poll is left alone; only a
    /// missing, exhausted, or abandoned-locked row is replaced
    /// (PAG-17 Q11: `replaceLockedBefore`).
    pub async fn enqueue_keep_existing(
        &self,
        job: &Job,
        replace_locked_before: Option<DateTime<Utc>>,
    ) -> Result<()> {
        enqueue_query(ENQUEUE_KEEP_EXISTING_SQL, job)
            .execute(&self.pool)
            .await?;
        if let Some(cutoff) = replace_locked_before {
            enqueue_query(REPLACE_STALE_JOB_SQL, job)
                .bind(cutoff)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    /// Renew the caller's lease while it is still live and owned.
    /// False means the lease was lost (expired or taken over).
    pub async fn renew(&self, claimed: &ClaimedJob) -> Result<bool> {
        let renewal = sqlx::query(RENEW_JOB_SQL)
            .bind(claimed.id)
            .bind(&claimed.locked_by)
            .bind(LEASE_SECS.to_string())
            .bind(&claimed.queue_name);
        let done = if let Some(name) = &claimed.queue_name {
            let mut tx = self.pool.begin_with(BEGIN_READ_COMMITTED).await?;
            // A heartbeat must not race past another worker's expiry check.
            sqlx::query(LOCK_QUEUE_SQL)
                .bind(name)
                .execute(&mut *tx)
                .await?;
            let done = renewal.execute(&mut *tx).await?;
            tx.commit().await?;
            done
        } else {
            renewal.execute(&self.pool).await?
        };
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

    /// Cancel a queued job inside the caller's transaction
    /// (TS `cancelIn`): the cancel commits or rolls back with it.
    pub async fn cancel_in(tx: &mut Transaction<'_, Postgres>, replace_key: &str) -> Result<bool> {
        let done = sqlx::query(CANCEL_JOB_SQL)
            .bind(replace_key)
            .execute(&mut **tx)
            .await?;
        Ok(done.rows_affected() > 0)
    }
}

#[cfg(test)]
#[path = "../tests/pg_named_queues/claim_recheck.rs"]
mod claim_recheck;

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
        assert!(CLAIM_JOB_SQL.contains("locked_at <= now()"));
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
        assert!(RENEW_JOB_SQL.contains("locked_at > statement_timestamp()"));
        assert!(ENQUEUE_JOB_SQL.contains("locked_by IS NULL"));
    }
}
