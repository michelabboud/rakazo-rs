//! TS source: ~/projects/rakazo/packages/testkit/src/cli/topology.ts
//! (recovery leg: enqueue while the worker is stopped, then the restarted
//! worker completes the queued run; `queued.run.status === "queued"` before
//! restart, `completed` after)
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/run-wakeup.ts
//! (`run.continue` job: ids-only payload, replace key `run:<id>`)
//!
//! Gated topology drill for the Rust lease queue: runs only when
//! TEST_DATABASE_URL is set (point it at a disposable Postgres, e.g.
//! `postgres:18-alpine`); when unset it passes as skipped, mirroring
//! `queue_pg_postgres.rs`. The drill mirrors the TS topology recovery leg
//! at queue level (the full compose topology — api/web/supervisor — has
//! no Rust compose stack yet):
//!
//! 1. migrate: install `rakazo_jobs` on the disposable database;
//! 2. enqueue a `run.continue` job while no worker is claiming (the
//!    "worker stopped" phase) and assert the row sits queued;
//! 3. restart: a fresh pool/queue (new process lifetime) claims the job;
//! 4. dispatch: the claimed job runs through the in-memory worker twin
//!    (`MemoryJobQueue`: enqueue -> claim -> ack) to completion;
//! 5. ack the Postgres claim and assert the queue is drained.
//!
//! Rows use a unique queue name and replace key so a shared dev database
//! is not disturbed beyond this test's own row (unscoped claims would
//! otherwise see unrelated due rows, as in `queue_pg_postgres.rs`).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use rakazo_db::MemoryJobQueue;
use rakazo_db::queue_pg::{Job, PgJobQueue};
use sqlx::postgres::PgPoolOptions;

const CLAIM_DEADLINE: Duration = Duration::from_secs(30);
const CLAIM_POLL: Duration = Duration::from_millis(100);

fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

const RUN_CONTINUE_TASK: &str = "run.continue";

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn queued_run_job_survives_worker_restart_and_dispatches() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    let queue = PgJobQueue::new(pool.clone());
    queue.migrate().await.expect("install rakazo_jobs table");

    let n = nonce();
    let qname = format!("topology-{n}");
    let run_id = format!("topology-run-{n}");
    let replace_key = format!("run:{run_id}");

    // Clean leftovers from an earlier interrupted run with the same ids.
    sqlx::query("DELETE FROM public.rakazo_jobs WHERE key = $1")
        .bind(&replace_key)
        .execute(&pool)
        .await
        .expect("cleanup stale topology row");

    // Phase 1 (worker stopped): enqueue the run job; nobody claims yet.
    queue
        .enqueue(&Job {
            name: RUN_CONTINUE_TASK.into(),
            payload: serde_json::json!({"runId": run_id}),
            queue_name: Some(qname.clone()),
            available_at: None,
            max_attempts: None,
            replace_key: Some(replace_key.clone()),
        })
        .await
        .expect("enqueue run.continue");

    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.rakazo_jobs \
         WHERE key = $1 AND locked_at IS NULL AND locked_by IS NULL",
    )
    .bind(&replace_key)
    .fetch_one(&pool)
    .await
    .expect("count queued topology row");
    assert_eq!(queued, 1, "run job sits queued while the worker is down");

    // Phase 2 (worker restart): drop the first pool lifetime entirely and
    // claim from a fresh connection, as a restarted worker process would.
    pool.close().await;
    let pool2 = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("reconnect after simulated worker restart");
    let restarted_queue = PgJobQueue::new(pool2.clone());
    // Poll, as a worker does: a job enqueued "now" is briefly not due when the host steps its
    // clock back between the enqueue and the claim.
    let claimed = tokio::time::timeout(CLAIM_DEADLINE, async {
        loop {
            let claim = restarted_queue
                .claim("topology-worker-restart", Some(&qname))
                .await
                .expect("claim after restart");
            if let Some(job) = claim {
                break job;
            }
            tokio::time::sleep(CLAIM_POLL).await;
        }
    })
    .await
    .expect("queued run job claimed after restart");
    assert_eq!(claimed.name, RUN_CONTINUE_TASK);
    assert_eq!(claimed.payload["runId"], run_id);
    assert_eq!(claimed.replace_key.as_deref(), Some(replace_key.as_str()));
    assert_eq!(claimed.attempts, 1);
    assert_eq!(claimed.locked_by, "topology-worker-restart");

    // Phase 3 (memory worker dispatch completes): hand the claimed job to
    // the in-memory twin and run it enqueue -> claim -> ack to completion,
    // as `bins/worker` dispatch does over `WorkerQueue::memory()`.
    let memory = MemoryJobQueue::new();
    memory.enqueue(Job {
        name: claimed.name.clone(),
        payload: claimed.payload.clone(),
        queue_name: claimed.queue_name.clone(),
        available_at: None,
        max_attempts: Some(claimed.max_attempts),
        replace_key: claimed.replace_key.clone(),
    });
    let dispatched = memory
        .claim("memory-worker", Some(&qname), Utc::now())
        .expect("memory dispatch claims the run job");
    assert_eq!(dispatched.name, RUN_CONTINUE_TASK);
    assert_eq!(dispatched.payload["runId"], run_id);
    assert_eq!(dispatched.attempts, 1);
    assert!(
        memory.ack(&dispatched),
        "memory worker dispatch completes (acked)"
    );
    assert!(memory.is_empty(), "memory queue drained after dispatch");

    // Ack the Postgres claim only after dispatch completed; the queue
    // must then be drained for this topology queue.
    assert!(
        restarted_queue.ack(&claimed).await.expect("ack pg claim"),
        "owner-fenced ack after dispatch"
    );
    assert!(
        restarted_queue
            .claim("topology-worker-restart", Some(&qname))
            .await
            .expect("claim after ack")
            .is_none(),
        "topology queue drained after ack"
    );

    // Best-effort cleanup of this test's row.
    sqlx::query("DELETE FROM public.rakazo_jobs WHERE key = $1")
        .bind(&replace_key)
        .execute(&pool2)
        .await
        .expect("cleanup topology row");
    pool2.close().await;
}
