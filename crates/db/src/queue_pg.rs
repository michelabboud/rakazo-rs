//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/wakeup.ts
//! TS source: ~/projects/rakazo/packages/db/src/database/database-access.ts
//!
//! Postgres lease-queue execution over sqlx, bound to the SQL constants in
//! [`crate::queue`] (the `WAKEUP_DRIVER=graphile` twin of
//! GraphileJobPublisher/GraphileJobWorkerHost in wakeup.ts). The base
//! [`PgJobQueue`] (migrate/enqueue/claim/ack/nack/expire_leases/cancel)
//! is implemented in queue.rs; this module adds the lease-parameterized
//! claim/expire pair executing the same `CLAIM_JOB_SQL` /
//! `EXPIRE_LEASES_SQL` constants with a caller-supplied lease, mirroring
//! `MemoryJobQueue::with_lease_secs` so tests can use short leases
//! instead of manipulating rows.

use sqlx::Row;

pub use crate::queue::{ClaimedJob, Job, PgJobQueue};

use crate::error::Result;
use crate::queue::{CLAIM_JOB_SQL, EXPIRE_LEASES_SQL};

impl PgJobQueue {
    /// Claim the next due job for `worker` with an explicit lease
    /// (seconds). Same SQL and owner fencing as `claim`, which uses the
    /// default 5-minute `LEASE_SECS`.
    pub async fn claim_with_lease_secs(
        &self,
        worker: &str,
        queue: Option<&str>,
        lease_secs: i64,
    ) -> Result<Option<ClaimedJob>> {
        let row = sqlx::query(CLAIM_JOB_SQL)
            .bind(worker)
            .bind(queue)
            .bind(lease_secs.to_string())
            .fetch_optional(self.pool())
            .await?;
        Ok(row.map(|r| ClaimedJob {
            id: r.get("id"),
            name: r.get("task"),
            payload: r.get("payload"),
            queue_name: r.get("queue_name"),
            attempts: r.get("attempts"),
            max_attempts: r.get("max_attempts"),
            replace_key: r.get("key"),
            locked_by: worker.to_string(),
        }))
    }

    /// Free leases older than `lease_secs`. Same SQL as `expire_leases`,
    /// which uses the default 5-minute lease.
    pub async fn expire_leases_with_lease_secs(&self, lease_secs: i64) -> Result<u64> {
        let done = sqlx::query(EXPIRE_LEASES_SQL)
            .bind(lease_secs.to_string())
            .execute(self.pool())
            .await?;
        Ok(done.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use crate::queue::{CLAIM_JOB_SQL, EXPIRE_LEASES_SQL, LEASE_SECS};

    #[test]
    fn lease_parameterized_sql_uses_seconds_interval_cast() {
        // Both constants take the lease as a single text seconds parameter
        // cast to an interval, so claim_with_lease_secs /
        // expire_leases_with_lease_secs only change $3 / $1.
        assert!(CLAIM_JOB_SQL.contains("($3 || ' seconds')::interval"));
        assert!(EXPIRE_LEASES_SQL.contains("($1 || ' seconds')::interval"));
        assert_eq!(LEASE_SECS, 300);
    }
}
