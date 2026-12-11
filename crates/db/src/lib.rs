//! TS source: ~/projects/rakazo/packages/db/src/index.ts
//! TS source: ~/projects/rakazo/packages/db/src/database/client.ts
//! TS source: ~/projects/rakazo/packages/db/src/database/database-access.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/wakeup.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/in-memory-job-queue.ts
//!
//! Data layer: three sqlx pools (app / migration owner / realtime) and the
//! Postgres lease job queue with its in-memory twin. Postgres is the only
//! datastore; queue and realtime stay on it, exactly as in TypeScript.

pub mod error;
pub mod memory_queue;
pub mod pool;
pub mod queue;

pub use error::{DbError, Result};
pub use memory_queue::MemoryJobQueue;
pub use pool::{
    DEFAULT_DB_POOL_MAX, DEFAULT_POOL_MAX, DatabaseUrls, RUNTIME_ROLE, SINGLE_DATABASE_URL_WARNING,
    database_urls, db_pool_max, login_of, parse_positive_integer,
};
pub use queue::{
    ACK_JOB_SQL, CANCEL_JOB_SQL, CLAIM_JOB_SQL, CREATE_JOBS_TABLE_SQL, ClaimedJob,
    DEFAULT_MAX_ATTEMPTS, ENQUEUE_JOB_SQL, EXPIRE_LEASES_SQL, GRANT_JOB_QUEUE_SQL,
    JOB_QUEUE_POLICY, Job, LEASE_SECS, NACK_JOB_SQL, PgJobQueue,
};

/// Identifies the originating TypeScript module for this crate.
pub const TS_SOURCE: &str = "packages/db/src/index.ts";

#[cfg(test)]
mod tests {
    #[test]
    fn ts_source_recorded() {
        assert!(!super::TS_SOURCE.is_empty());
    }
}
