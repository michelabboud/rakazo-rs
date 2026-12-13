//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/wakeup.postgres.test.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/run-wakeup.postgres.test.ts
//!
//! Gated integration test for the Postgres lease queue: runs only when
//! TEST_DATABASE_URL is set (point it at a disposable Postgres, e.g.
//! `postgres:18-alpine`); when unset it passes as skipped, mirroring the
//! opt-in postgres suites in TS. Installs the table via
//! CREATE_JOBS_TABLE_SQL (through PgJobQueue::migrate) and exercises
//! enqueue -> claim -> ack with owner fencing, replace-key upsert,
//! nack delay, short-lease reclaim, lease expiry, and cancel. All rows
//! use a unique key/queue prefix so a shared dev database is not
//! disturbed beyond this test's own rows; the table is expected to be
//! disposable because claims are queue-scoped but unscoped (queue_name
//! NULL) rows anywhere in the table remain claimable.

use std::time::{SystemTime, UNIX_EPOCH};

use rakazo_db::queue_pg::{Job, PgJobQueue};
use sqlx::{PgPool, postgres::PgPoolOptions};

const LEASE_SECS: i64 = 60;

fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

fn job(queue: &str, key: &str, run_id: &str) -> Job {
    Job {
        name: "run.continue".into(),
        payload: serde_json::json!({"runId": run_id}),
        queue_name: Some(queue.into()),
        // Due in the past: the host may step its clock back right after the insert.
        available_at: Some(chrono::DateTime::UNIX_EPOCH),
        max_attempts: None,
        replace_key: Some(key.into()),
    }
}

/// Age a lease past its end in the database, because the host may step its
/// clock back while a test waits for a short one.
async fn expire_lease(pool: &PgPool, key: &str) {
    let aged = sqlx::query(
        "UPDATE public.rakazo_jobs SET locked_at = locked_at - interval '1 hour' \
         WHERE key = $1 AND locked_at IS NOT NULL",
    )
    .bind(key)
    .execute(pool)
    .await
    .expect("age lease");
    assert_eq!(aged.rows_affected(), 1);
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn enqueue_claim_ack_and_lease_reclaim() {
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
    let qname = format!("qpg-{n}");
    let prefix = format!("queue-pg-test-{n}-");
    let key = |suffix: &str| format!("{prefix}{suffix}");

    // Clean leftovers from an earlier interrupted run with same prefix shape.
    sqlx::query("DELETE FROM public.rakazo_jobs WHERE key LIKE $1")
        .bind("queue-pg-test-%")
        .execute(&pool)
        .await
        .expect("cleanup stale test rows");

    // enqueue -> claim -> owner-fenced ack.
    queue
        .enqueue(&job(&qname, &key("a"), "pg-test-1"))
        .await
        .expect("enqueue a");
    let claimed = queue
        .claim("w1", Some(&qname))
        .await
        .expect("claim a")
        .expect("job a claimed");
    assert_eq!(claimed.name, "run.continue");
    assert_eq!(claimed.payload["runId"], "pg-test-1");
    assert_eq!(claimed.attempts, 1);
    assert_eq!(claimed.replace_key.as_deref(), Some(key("a").as_str()));
    assert!(
        queue
            .claim("w2", Some(&qname))
            .await
            .expect("claim while locked")
            .is_none(),
        "locked job is not claimable"
    );
    // An identical wake for the same key while claimed coalesces: the
    // live lease is not cleared and attempts are not reset (H4).
    queue
        .enqueue(&job(&qname, &key("a"), "pg-test-1"))
        .await
        .expect("coalescing enqueue while claimed");
    let attempts: i32 = sqlx::query_scalar("SELECT attempts FROM public.rakazo_jobs WHERE key = $1")
        .bind(key("a"))
        .fetch_one(&pool)
        .await
        .expect("read attempts after coalesced enqueue");
    assert_eq!(attempts, 1, "coalesced wake keeps the live claim's attempts");
    assert!(
        queue
            .claim("w2", Some(&qname))
            .await
            .expect("claim after coalesced enqueue")
            .is_none(),
        "coalesced wake does not free the locked job"
    );
    let mut thief = claimed.clone();
    thief.locked_by = "thief".into();
    assert!(
        !queue.ack(&thief).await.expect("thief ack"),
        "ack is owner-fenced"
    );
    assert!(
        !queue.nack(&thief, 0).await.expect("thief nack"),
        "nack is owner-fenced"
    );
    assert!(
        !queue.renew(&thief).await.expect("thief renew"),
        "renew is owner-fenced"
    );
    assert!(
        queue.renew(&claimed).await.expect("owner renew"),
        "owner renew extends the live lease"
    );
    assert!(
        queue.ack(&claimed).await.expect("owner ack"),
        "owner ack deletes"
    );
    assert!(
        queue
            .claim("w1", Some(&qname))
            .await
            .expect("claim after ack")
            .is_none(),
        "acked job is gone"
    );

    // Replace-key upsert: second enqueue swaps payload, resets attempts.
    queue
        .enqueue(&job(&qname, &key("k"), "old"))
        .await
        .expect("enqueue k1");
    queue
        .enqueue(&job(&qname, &key("k"), "new"))
        .await
        .expect("enqueue k2 replaces");
    let replaced = queue
        .claim("w1", Some(&qname))
        .await
        .expect("claim k")
        .expect("job k claimed");
    assert_eq!(replaced.payload["runId"], "new");
    assert_eq!(replaced.attempts, 1);
    assert!(queue.ack(&replaced).await.expect("ack k"));

    // Nack with a long delay gates availability until run_at is moved.
    queue
        .enqueue(&job(&qname, &key("n"), "nack-1"))
        .await
        .expect("enqueue n");
    let nacked = queue
        .claim("w1", Some(&qname))
        .await
        .expect("claim n")
        .expect("job n claimed");
    assert!(queue.nack(&nacked, 3600).await.expect("nack n"));
    assert!(
        queue
            .claim("w1", Some(&qname))
            .await
            .expect("claim delayed n")
            .is_none(),
        "nacked job waits out its delay"
    );
    sqlx::query("UPDATE public.rakazo_jobs SET run_at = now() - interval '1 hour' WHERE key = $1")
        .bind(key("n"))
        .execute(&pool)
        .await
        .expect("make n due");
    let redelivered = queue
        .claim("w2", Some(&qname))
        .await
        .expect("reclaim n")
        .expect("job n claimable after run_at moved");
    assert_eq!(redelivered.id, nacked.id);
    assert_eq!(redelivered.attempts, 2);
    assert!(queue.ack(&redelivered).await.expect("ack n"));

    // Lease reclaim: a lease of a dead worker runs out,
    // then a second worker reclaims the same row after expiry.
    queue
        .enqueue(&job(&qname, &key("lease"), "lease-1"))
        .await
        .expect("enqueue lease");
    let dead = queue
        .claim_with_lease_secs("dead", Some(&qname), LEASE_SECS)
        .await
        .expect("dead claim")
        .expect("lease job claimed by dead worker");
    assert!(
        queue
            .claim_with_lease_secs("w2", Some(&qname), LEASE_SECS)
            .await
            .expect("claim before expiry")
            .is_none(),
        "lease still valid immediately after claim"
    );
    expire_lease(&pool, &key("lease")).await;
    let reclaimed = queue
        .claim_with_lease_secs("w2", Some(&qname), LEASE_SECS)
        .await
        .expect("reclaim after expiry")
        .expect("expired lease reclaimed");
    assert_eq!(reclaimed.id, dead.id);
    assert_eq!(reclaimed.attempts, 2);
    assert_eq!(reclaimed.locked_by, "w2");
    assert!(
        !queue.ack(&dead).await.expect("dead ack after reclaim"),
        "old owner fenced out"
    );
    assert!(queue.ack(&reclaimed).await.expect("reclaimer ack"));

    // expire_leases_with_lease_secs frees an expired lease for claiming.
    queue
        .enqueue(&job(&qname, &key("exp"), "exp-1"))
        .await
        .expect("enqueue exp");
    queue
        .claim_with_lease_secs("dead", Some(&qname), LEASE_SECS)
        .await
        .expect("dead claim exp")
        .expect("exp job claimed");
    expire_lease(&pool, &key("exp")).await;
    let freed = queue
        .expire_leases_with_lease_secs(LEASE_SECS)
        .await
        .expect("expire leases");
    assert!(freed >= 1, "expired lease freed, got {freed}");
    let after_expire = queue
        .claim("w1", Some(&qname))
        .await
        .expect("claim after expire")
        .expect("expired job claimable");
    assert_eq!(after_expire.payload["runId"], "exp-1");
    assert!(queue.ack(&after_expire).await.expect("ack exp"));

    // Cancel by replace key removes the job before it can be claimed.
    queue
        .enqueue(&job(&qname, &key("c"), "cancel-1"))
        .await
        .expect("enqueue c");
    assert!(queue.cancel(&key("c")).await.expect("cancel c"));
    assert!(!queue.cancel(&key("c")).await.expect("cancel c again"));
    assert!(
        queue
            .claim("w1", Some(&qname))
            .await
            .expect("claim after cancel")
            .is_none(),
        "cancelled job never claimed"
    );

    // Supported-task claim filter (H11): an unsupported task ahead in
    // queue order is never claimed by a worker that does not support
    // it; the supported job behind it still runs, and the row remains
    // for a later capable worker.
    let mut future = job(&qname, &key("future"), "future-1");
    future.name = "future.task".into();
    queue.enqueue(&future).await.expect("enqueue future task");
    queue
        .enqueue(&job(&qname, &key("known"), "known-1"))
        .await
        .expect("enqueue known task");
    let supported = vec!["run.continue".to_string()];
    let known_claim = queue
        .claim_supported("w1", Some(&qname), &supported)
        .await
        .expect("supported claim")
        .expect("supported job claimed behind unsupported one");
    assert_eq!(known_claim.payload["runId"], "known-1");
    assert!(queue.ack(&known_claim).await.expect("ack known"));
    assert!(
        queue
            .claim_supported("w1", Some(&qname), &supported)
            .await
            .expect("supported claim after ack")
            .is_none(),
        "unsupported task is not claimed by an incapable worker"
    );
    assert!(
        queue
            .claim_supported("w1", Some(&qname), &[])
            .await
            .expect("empty supported claim")
            .is_none(),
        "empty supported list claims nothing"
    );
    let future_claim = queue
        .claim_supported("capable", Some(&qname), &["future.task".to_string()])
        .await
        .expect("capable claim")
        .expect("retained unsupported job claimable by capable worker");
    assert_eq!(future_claim.payload["runId"], "future-1");
    assert!(queue.ack(&future_claim).await.expect("ack future"));

    // Best-effort cleanup of this test's rows.
    sqlx::query("DELETE FROM public.rakazo_jobs WHERE key LIKE $1")
        .bind(prefix.as_str())
        .execute(&pool)
        .await
        .expect("cleanup test rows");
    pool.close().await;
}
