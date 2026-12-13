use std::time::Duration;

use rakazo_db::run_cancellation::{append_cancellation_event, cancel_locked_thread_run};

use super::*;
use crate::run_failure::repair_terminal_runs;
use crate::run_store::{PgRunStore, status_str};

#[path = "settlement_review.rs"]
mod review;

const WORKER: &str = "settlement-worker";
const LOCK_TIMEOUT: Duration = Duration::from_secs(20);

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_start_pause_and_completion_settle_the_canonical_run() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "lifecycle").await;
        let store = PgRunStore::new(db.pool.clone());
        let mut fence = claim(&store, &run, run.fence).await;
        let started = snapshot(&db, &run).await;
        assert_status(&started, RunStatus::Running, RunStatus::Queued);
        assert_eq!(
            started.mirror["status_history"],
            json!(["queued", "leased", "running"])
        );
        assert_eq!(started.run["leaseOwner"], WORKER);
        assert!(started.run["startedAt"].is_string());
        assert!(started.run["leaseExpiresAt"].is_string());
        assert_eq!(started.attempts[0]["fence"], started.run["leaseFence"]);
        assert_eq!(started.attempts[0]["status"], "running");

        let old_expiry: DateTime<Utc> = sqlx::query_scalar(
            r#"UPDATE runs SET "leaseExpiresAt" = statement_timestamp() + interval '1 minute'
               WHERE id = $1 RETURNING "leaseExpiresAt""#,
        )
        .bind(&run.run_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        let mut thread = db.pool.begin().await.unwrap();
        lock_thread(&mut thread, &db).await;
        assert!(
            tokio::time::timeout(LOCK_TIMEOUT, store.touch_fenced(&run.run_id, fence))
                .await
                .expect("heartbeat does not wait for the thread")
                .unwrap()
        );
        thread.commit().await.unwrap();
        let renewed = snapshot(&db, &run).await;
        assert_eq!(started.run["leaseFence"], renewed.run["leaseFence"]);
        let expiry: chrono::DateTime<Utc> =
            serde_json::from_value(renewed.run["leaseExpiresAt"].clone()).unwrap();
        assert!(expiry > old_expiry);

        let checkpoint = json!({"approvalPause": {"effectKey": "fixture"}});
        assert!(
            store
                .pause_for_approval_fenced(&run.run_id, fence, checkpoint.clone())
                .await
                .unwrap()
        );
        let waiting = snapshot(&db, &run).await;
        assert_status(&waiting, RunStatus::WaitingInput, RunStatus::Queued);
        assert!(waiting.run["leaseOwner"].is_null() && waiting.run["leaseExpiresAt"].is_null());
        assert_eq!(waiting.attempts[0]["status"], "waiting_input");
        assert!(waiting.attempts[0]["finishedAt"].is_string());
        assert_eq!(waiting.mirror["checkpoint"], checkpoint);
        assert!(waiting.run["checkpoint"].is_null());

        store
            .transition(&run.run_id, RunStatus::Queued)
            .await
            .unwrap();
        fence = claim(
            &store,
            &run,
            store.get(&run.run_id).await.unwrap().unwrap().fence,
        )
        .await;
        assert!(
            store
                .transition_fenced(&run.run_id, RunStatus::WaitingTakeover, fence)
                .await
                .unwrap()
        );
        let waiting = snapshot(&db, &run).await;
        assert_status(&waiting, RunStatus::WaitingTakeover, RunStatus::Queued);
        assert_eq!(waiting.attempts[1]["status"], "waiting_takeover");
        assert!(waiting.attempts[1]["finishedAt"].is_string());

        store
            .transition(&run.run_id, RunStatus::Queued)
            .await
            .unwrap();
        fence = claim(
            &store,
            &run,
            store.get(&run.run_id).await.unwrap().unwrap().fence,
        )
        .await;
        assert!(complete(&db, &run, fence).await);
        let finished = snapshot(&db, &run).await;
        assert_status(&finished, RunStatus::Completed, RunStatus::Completed);
        assert_eq!(finished.run["startedAt"], started.run["startedAt"]);
        assert!(finished.run["completedAt"].is_string());
        assert!(finished.run["firstResponseAt"].is_string());
        assert!(finished.run["error"].is_null());
        assert!(finished.run["leaseOwner"].is_null() && finished.run["leaseExpiresAt"].is_null());
        assert_eq!(finished.attempts[2]["status"], "completed");
        assert_eq!(
            finished.attempts[2]["finishedAt"],
            finished.run["completedAt"]
        );
        assert_eq!(terminal_events(&finished.mirror), ["done"]);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_retries_setup_and_settles_final_failure_with_safe_error() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "failure").await;
        let store = PgRunStore::new(db.pool.clone());
        let fence = claim(&store, &run, run.fence).await;
        assert_eq!(
            store
                .retry_setup_fenced(&run.run_id, fence, 60)
                .await
                .unwrap(),
            Some(true)
        );
        let retry = snapshot(&db, &run).await;
        assert_status(&retry, RunStatus::Queued, RunStatus::Queued);
        assert!(retry.run["wakeAt"].is_string());
        assert!(retry.run["leaseOwner"].is_null() && retry.run["leaseExpiresAt"].is_null());
        assert!(retry.run["completedAt"].is_null() && retry.run["error"].is_null());
        assert_eq!(retry.attempts[0]["status"], "setup_failed");
        assert!(retry.attempts[0]["finishedAt"].is_string());
        assert!(terminal_events(&retry.mirror).is_empty());

        // Make the retry due explicitly. No test waits for a lease or a backoff timer.
        sqlx::query(r#"UPDATE runs SET "wakeAt" = $2 WHERE id = $1"#)
            .bind(&run.run_id)
            .bind(baseline(0))
            .execute(&db.pool)
            .await
            .unwrap();
        let next = claim(
            &store,
            &run,
            store.get(&run.run_id).await.unwrap().unwrap().fence,
        )
        .await;
        let failure = crate::run_failure::runtime_failure_message(
            &rakazo_adapters::AgentRuntimeError::Failed(
                "500: fixture provider diagnostics".to_owned(),
            ),
        );
        let runs = RunStore::Pg(store);
        assert!(
            crate::run_failure::fail_run(&runs, &run.run_id, next, &failure)
                .await
                .unwrap()
        );
        let failed = snapshot(&db, &run).await;
        assert_status(&failed, RunStatus::Failed, RunStatus::Failed);
        assert_eq!(failed.run["error"], "The model provider returned HTTP 500.");
        assert_eq!(failed.attempts[1]["error"], failed.run["error"]);
        assert_eq!(failed.attempts[1]["status"], "failed");
        assert_eq!(failed.attempts[1]["finishedAt"], failed.run["completedAt"]);
        assert_eq!(terminal_events(&failed.mirror), ["error"]);
        let jobs: i64 =
            sqlx::query_scalar("SELECT count(*) FROM public.rakazo_jobs WHERE key = $1")
                .bind(crate::messaging_delivery::reply_job_key(&run.run_id))
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(jobs, 1);
        assert!(
            !crate::run_failure::fail_run(&runs, &run.run_id, next, &failure)
                .await
                .unwrap()
        );
        assert!(failed == snapshot(&db, &run).await);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_reclaim_rejects_every_write_from_the_stale_fence() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "reclaim").await;
        let store = PgRunStore::new(db.pool.clone());
        let stale = claim(&store, &run, run.fence).await;
        let current = claim(&store, &run, stale).await;
        assert!(current > stale);
        let reclaimed = snapshot(&db, &run).await;
        assert_eq!(reclaimed.attempts[0]["status"], "interrupted");
        assert_eq!(reclaimed.attempts[1]["status"], "running");
        assert_eq!(reclaimed.attempts[1]["fence"], reclaimed.run["leaseFence"]);
        assert_eq!(reclaimed.mirror["events"][0]["kind"], "attempt_reset");
        assert!(!store.touch_fenced(&run.run_id, stale).await.unwrap());
        assert!(
            !store
                .transition_fenced(&run.run_id, RunStatus::Queued, stale)
                .await
                .unwrap()
        );
        assert!(!complete(&db, &run, stale).await);
        assert!(
            !crate::run_failure::fail_run(
                &RunStore::Pg(store),
                &run.run_id,
                stale,
                "Fixture failure",
            )
            .await
            .unwrap()
        );
        assert!(reclaimed == snapshot(&db, &run).await);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_expired_lease_cannot_heartbeat_or_finalize_before_reclaim() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "expired_lease").await;
        let store = PgRunStore::new(db.pool.clone());
        let expired = claim(&store, &run, run.fence).await;
        sqlx::query(r#"UPDATE runs SET "leaseExpiresAt" = $2 WHERE id = $1"#)
            .bind(&run.run_id)
            .bind(baseline(0))
            .execute(&db.pool)
            .await
            .unwrap();
        let before = snapshot(&db, &run).await;
        assert!(!store.touch_fenced(&run.run_id, expired).await.unwrap());
        assert!(
            !store
                .record_event_fenced(
                    &run.run_id,
                    &rakazo_adapters::AgentRuntimeEvent::Turn,
                    expired
                )
                .await
                .unwrap()
        );
        assert!(!complete(&db, &run, expired).await);
        assert!(before == snapshot(&db, &run).await);

        let replacement = claim(&store, &run, expired).await;
        assert!(complete(&db, &run, replacement).await);
        let finished = snapshot(&db, &run).await;
        assert_status(&finished, RunStatus::Completed, RunStatus::Completed);
        assert_eq!(finished.attempts[0]["status"], "interrupted");
        assert_eq!(finished.attempts[1]["status"], "completed");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_respects_a_terminal_canonical_run_even_with_a_current_copy_fence() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "external_stop").await;
        let store = PgRunStore::new(db.pool.clone());
        let fence = claim(&store, &run, run.fence).await;
        // The TypeScript side can cancel a canonical run without touching its copy.
        sqlx::query(
            r#"UPDATE runs SET status = 'cancelled', "leaseOwner" = NULL,
                       "leaseExpiresAt" = NULL, "completedAt" = $2, "updatedAt" = $2
                       WHERE id = $1"#,
        )
        .bind(&run.run_id)
        .bind(baseline(0))
        .execute(&db.pool)
        .await
        .unwrap();
        let stopped = snapshot(&db, &run).await;
        assert!(!complete(&db, &run, fence).await);
        let followed = snapshot(&db, &run).await;
        assert_eq!(followed.run, stopped.run);
        assert_eq!(followed.task, stopped.task);
        assert_eq!(followed.attempts, stopped.attempts);
        assert_eq!(followed.mirror["status"], "cancelled");
        assert_eq!(terminal_events(&followed.mirror), ["cancelled"]);
        assert!(store.create(run.clone()).await.is_err());
        assert!(followed == snapshot(&db, &run).await);
        assert!(!store.touch_fenced(&run.run_id, fence).await.unwrap());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_and_cancellation_race_with_one_winner_and_one_terminal_event() {
    with_fixture(|db| async move {
        for completion_first in [false, true] {
            let suffix = if completion_first {
                "finish_first"
            } else {
                "cancel_first"
            };
            let run = paired_run(&db, suffix).await;
            let store = PgRunStore::new(db.pool.clone());
            let fence = claim(&store, &run, run.fence).await;
            // Hold the copy like a heartbeat, so the first writer gets the thread
            // and the second waits behind it before either can change the run.
            let mut gate = db.pool.begin().await.unwrap();
            let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *gate)
                .await
                .unwrap();
            sqlx::query("SELECT run_id FROM public.rakazo_runs WHERE run_id = $1 FOR UPDATE")
                .bind(&run.run_id)
                .fetch_one(&mut *gate)
                .await
                .unwrap();
            let writer = |completion, db: Arc<Fixture>, run: RunRecord| async move {
                let won = if completion {
                    complete(&db, &run, fence).await
                } else {
                    cancel(&db, &run).await
                };
                (completion, won)
            };
            let mut writers = tokio::task::JoinSet::new();
            writers.spawn(writer(completion_first, Arc::clone(&db), run.clone()));
            wait_for_blocked_writers(&db, gate_pid, false).await;
            writers.spawn(writer(!completion_first, Arc::clone(&db), run.clone()));
            wait_for_blocked_writers(&db, gate_pid, true).await;
            gate.commit().await.unwrap();
            for _ in 0..2 {
                let (completion, won) = writers.join_next().await.unwrap().unwrap();
                assert_eq!(won, completion == completion_first);
            }

            let result = snapshot(&db, &run).await;
            let expected = if completion_first {
                RunStatus::Completed
            } else {
                RunStatus::Cancelled
            };
            assert_status(&result, expected, expected);
            assert_eq!(result.attempts[0]["status"], status_str(expected));
            assert_eq!(
                terminal_events(&result.mirror),
                [if completion_first {
                    "done"
                } else {
                    "cancelled"
                }]
            );
            let events: Vec<String> =
                sqlx::query_scalar(r#"SELECT type FROM events WHERE "runId" = $1 ORDER BY seq"#)
                    .bind(&run.run_id)
                    .fetch_all(&db.pool)
                    .await
                    .unwrap();
            assert_eq!(
                events,
                [if completion_first {
                    "thread.message.created"
                } else {
                    "run.cancelled"
                }]
            );
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_finishes_a_copy_without_a_canonical_run() {
    with_fixture(|db| async move {
        let run = fixture_run(&db, "public", "api").await;
        let store = PgRunStore::new(db.pool.clone());
        let fence = claim(&store, &run, run.fence).await;
        assert!(store.touch_fenced(&run.run_id, fence).await.unwrap());
        assert!(complete(&db, &run, fence).await);
        let copy = store.get(&run.run_id).await.unwrap().unwrap();
        assert_eq!(copy.status, RunStatus::Completed);
        assert_eq!(copy.events[0].kind, "done");
        assert!(!has_canonical(&db, &run).await);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_abandonment_settles_the_run_task_and_lost_attempt() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "lost_worker").await;
        let store = PgRunStore::new(db.pool.clone());
        let fence = claim(&store, &run, run.fence).await;
        sqlx::query(r#"UPDATE runs SET "leaseExpiresAt" = $2 WHERE id = $1"#)
            .bind(&run.run_id)
            .bind(baseline(0))
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE public.rakazo_runs SET updated_at = $2 WHERE run_id = $1")
            .bind(&run.run_id)
            .bind(baseline(0))
            .execute(&db.pool)
            .await
            .unwrap();
        assert!(
            crate::run_failure::settle_abandoned_run(&db.pool, &run.run_id, fence)
                .await
                .unwrap()
        );

        let failed = snapshot(&db, &run).await;
        assert_status(&failed, RunStatus::Failed, RunStatus::Failed);
        assert_eq!(failed.attempts[0]["status"], "failed");
        assert_eq!(terminal_events(&failed.mirror), ["error"]);
        assert!(!store.touch_fenced(&run.run_id, fence).await.unwrap());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_repair_runs_twice_and_only_settles_matching_final_copies() {
    with_fixture(|db| async move {
        let legacy = paired_run(&db, "historical").await;
        let live = paired_run(&db, "live").await;
        let canonical_only = paired_run(&db, "ts_only").await;
        let public = fixture_run(&db, "public", "api").await;
        let finished = baseline(120);
        for run in [&legacy, &public] {
            sqlx::query("UPDATE public.rakazo_runs SET status = 'failed', updated_at = $2 WHERE run_id = $1")
                .bind(&run.run_id).bind(finished).execute(&db.pool).await.unwrap();
        }
        sqlx::query("DELETE FROM public.rakazo_runs WHERE run_id = $1")
            .bind(&canonical_only.run_id).execute(&db.pool).await.unwrap();

        let before_live = snapshot(&db, &live).await;
        repair_terminal_runs(&db.pool).await.unwrap();
        let once = snapshot(&db, &legacy).await;
        assert_status(&once, RunStatus::Failed, RunStatus::Failed);
        let completed_at: DateTime<Utc> = serde_json::from_value(once.run["completedAt"].clone()).unwrap();
        assert_eq!(completed_at, finished);
        assert_eq!(once.run["error"], rakazo_db::public_tasks::TASK_FAILURE_MESSAGE);
        assert!(once.attempts.as_array().unwrap().is_empty());
        assert!(!has_canonical(&db, &public).await);
        let ts_only_status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
            .bind(&canonical_only.run_id).fetch_one(&db.pool).await.unwrap();
        assert_eq!(ts_only_status, "queued");

        repair_terminal_runs(&db.pool).await.unwrap();
        assert!(once == snapshot(&db, &legacy).await);
        assert!(before_live == snapshot(&db, &live).await);
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_paired_claim_requires_the_current_queue_lease() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "queue_lease").await;
        let store = PgRunStore::new(db.pool.clone());
        let queue = PgJobQueue::new(db.pool.clone());
        let queue_name = db.id("queue");
        queue
            .enqueue(&Job {
                name: RUN_CONTINUE_TASK.into(),
                payload: json!({"runId": run.run_id}),
                queue_name: Some(queue_name.clone()),
                available_at: Some(baseline(0)),
                max_attempts: None,
                replace_key: Some(format!("run:{}", run.run_id)),
            })
            .await
            .unwrap();
        let job = queue
            .claim(WORKER, Some(&queue_name))
            .await
            .unwrap()
            .unwrap();
        sqlx::query("UPDATE public.rakazo_jobs SET locked_at = $2 WHERE id = $1")
            .bind(job.id)
            .bind(baseline(0))
            .execute(&db.pool)
            .await
            .unwrap();
        let before = snapshot(&db, &run).await;
        assert_eq!(
            store
                .claim_fenced(&run.run_id, run.fence, WORKER, Some(&job))
                .await
                .unwrap(),
            None
        );
        assert!(before == snapshot(&db, &run).await);

        let replacement = queue
            .claim("replacement", Some(&queue_name))
            .await
            .unwrap()
            .unwrap();
        let fence = store
            .claim_fenced(&run.run_id, run.fence, "replacement", Some(&replacement))
            .await
            .unwrap()
            .unwrap();
        let exact_lease: bool = sqlx::query_scalar(
            r#"SELECT r."leaseExpiresAt" = j.locked_at + make_interval(secs => $3::bigint)
               FROM runs r, public.rakazo_jobs j WHERE r.id = $1 AND j.id = $2"#,
        )
        .bind(&run.run_id)
        .bind(replacement.id)
        .bind(rakazo_db::queue::LEASE_SECS)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(exact_lease);
        assert!(queue.renew(&replacement).await.unwrap());
        assert!(
            store
                .touch(&run.run_id, fence, Some(&replacement))
                .await
                .unwrap()
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_message_and_run_settlement_roll_back_when_the_task_cannot_settle() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "wrong_task_scope").await;
        let store = PgRunStore::new(db.pool.clone());
        let fence = claim(&store, &run, run.fence).await;
        let other_bot = db.id("other_bot");
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
               VALUES ($1, $2, $3, 'Other bot', 'blue', now())"#,
        )
        .bind(&other_bot)
        .bind(&db.space)
        .bind(&db.owner)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(r#"UPDATE tasks SET "botId" = $2 WHERE id = $1"#)
            .bind(&run.run_id)
            .bind(&other_bot)
            .execute(&db.pool)
            .await
            .unwrap();

        let before = snapshot(&db, &run).await;
        let error = crate::bot_message::persist_bot_completion(
            &db.pool,
            None,
            &run.run_id,
            &db.bot,
            &db.thread,
            fence,
            "Fixture reply",
        )
        .await
        .unwrap_err();
        assert_eq!(error, "bot completion storage failed");
        assert!(before == snapshot(&db, &run).await);
        let writes: i64 = sqlx::query_scalar(
            r#"SELECT (SELECT count(*) FROM messages WHERE "runId" = $1)
                    + (SELECT count(*) FROM events WHERE "runId" = $1)"#,
        )
        .bind(&run.run_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(writes, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_writes_prisma_wall_times_as_utc_in_a_non_utc_session() {
    use sqlx::{AssertSqlSafe, postgres::PgConnectOptions};
    let options: PgConnectOptions = std::env::var("TEST_DATABASE_URL")
        .expect("requires TEST_DATABASE_URL")
        .parse()
        .unwrap();
    let admin = PgPool::connect_with(options.clone()).await.unwrap();
    let schema: String = sqlx::query_scalar(
        "SELECT 'settlement_dates_' || replace(gen_random_uuid()::text, '-', '')",
    )
    .fetch_one(&admin)
    .await
    .unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    // sqlx asks for UTC at startup, so the zone has to be set on the open connection.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET TIME ZONE 'Pacific/Auckland'")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(options.options([("search_path", schema.as_str())]))
        .await
        .unwrap();

    let result = AssertUnwindSafe(async {
        rakazo_db::migrate_all(&pool).await.unwrap();
        crate::run_store::ensure_run_schema(&pool).await.unwrap();
        PgJobQueue::new(pool.clone()).migrate().await.unwrap();
        sqlx::raw_sql(
            r#"
            ALTER TABLE runs
                ALTER "leaseExpiresAt" TYPE timestamp(3) USING "leaseExpiresAt" AT TIME ZONE 'UTC',
                ALTER "startedAt" TYPE timestamp(3) USING "startedAt" AT TIME ZONE 'UTC',
                ALTER "completedAt" TYPE timestamp(3) USING "completedAt" AT TIME ZONE 'UTC',
                ALTER "wakeAt" TYPE timestamp(3) USING "wakeAt" AT TIME ZONE 'UTC',
                ALTER "firstResponseAt" TYPE timestamp(3) USING "firstResponseAt" AT TIME ZONE 'UTC',
                ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC';
            ALTER TABLE attempts
                ALTER "startedAt" TYPE timestamp(3) USING "startedAt" AT TIME ZONE 'UTC',
                ALTER "finishedAt" TYPE timestamp(3) USING "finishedAt" AT TIME ZONE 'UTC';
            ALTER TABLE tasks
                ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC';
            ALTER TABLE messages
                ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC';
            ALTER TABLE events
                ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC';
            "#,
        ).execute(&pool).await.unwrap();
        let db = Fixture::seed(pool.clone()).await;
        let check = AssertUnwindSafe(check_prisma_settlement(&db)).catch_unwind().await;
        db.cleanup().await;
        check
    }).catch_unwind().await;
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    match result {
        Ok(Ok(())) => {}
        Ok(Err(payload)) | Err(payload) => resume_unwind(payload),
    }
}

async fn check_prisma_settlement(db: &Fixture) {
    use rakazo_db::pg_timestamp::utc_timestamp;

    let zone: String = sqlx::query_scalar("SHOW TimeZone")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(zone, "Pacific/Auckland");
    let run = paired_run(db, "prisma_layout").await;
    let store = PgRunStore::new(db.pool.clone());
    let fence = claim(&store, &run, run.fence).await;
    let started = sqlx::query(
        r#"SELECT r."startedAt", w.updated_at, a."startedAt" AS attempt_start
           FROM runs r JOIN attempts a ON a."runId" = r.id
           JOIN public.rakazo_runs w ON w.run_id = r.id WHERE r.id = $1"#,
    )
    .bind(&run.run_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let start = utc_timestamp(&started, "startedAt").unwrap();
    assert_eq!(start, utc_timestamp(&started, "attempt_start").unwrap());
    let drift = start - utc_timestamp(&started, "updated_at").unwrap();
    assert!(drift.num_microseconds().unwrap().abs() <= 500);

    assert!(complete(db, &run, fence).await);
    let done = sqlx::query(
        r#"SELECT r."completedAt", r."firstResponseAt", w.updated_at, a."finishedAt",
                  t."updatedAt" AS task_updated, e."createdAt" AS response_created
           FROM runs r JOIN attempts a ON a."runId" = r.id
           JOIN tasks t ON t.id = r."taskId" JOIN public.rakazo_runs w ON w.run_id = r.id
           JOIN events e ON e."runId" = r.id AND e.type = 'thread.message.created'
           WHERE r.id = $1"#,
    )
    .bind(&run.run_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let completed = utc_timestamp(&done, "completedAt").unwrap();
    assert_eq!(completed, utc_timestamp(&done, "firstResponseAt").unwrap());
    assert_eq!(completed, utc_timestamp(&done, "finishedAt").unwrap());
    assert_eq!(completed, utc_timestamp(&done, "task_updated").unwrap());
    assert_eq!(
        utc_timestamp(&done, "firstResponseAt").unwrap(),
        utc_timestamp(&done, "response_created").unwrap(),
    );
    let drift = completed - utc_timestamp(&done, "updated_at").unwrap();
    assert!(drift.num_microseconds().unwrap().abs() <= 500);
}

async fn paired_run(db: &Fixture, suffix: &str) -> RunRecord {
    let run = fixture_run(db, suffix, "routine").await;
    db.canonical_run(&run, &db.owner, "routine", None).await;
    run
}

async fn fixture_run(db: &Fixture, suffix: &str, trigger: &str) -> RunRecord {
    // Other PG tests run the abandoned-run sweep against this database.
    let seconds = Utc::now().timestamp() - BASE_TIME;
    db.run(suffix, &db.thread, &db.owner, trigger, seconds, "Test")
        .await
}

async fn claim(store: &PgRunStore, run: &RunRecord, fence: i64) -> i64 {
    store
        .claim_fenced(&run.run_id, fence, WORKER, None)
        .await
        .unwrap()
        .unwrap()
}

async fn complete(db: &Fixture, run: &RunRecord, fence: i64) -> bool {
    crate::bot_message::persist_bot_completion(
        &db.pool,
        None,
        &run.run_id,
        &db.bot,
        &db.thread,
        fence,
        "Fixture reply",
    )
    .await
    .unwrap()
}

async fn lock_thread(conn: &mut sqlx::PgConnection, db: &Fixture) {
    sqlx::query("SELECT id FROM threads WHERE id = $1 FOR UPDATE")
        .bind(&db.thread)
        .fetch_one(conn)
        .await
        .unwrap();
}

async fn cancel(db: &Fixture, run: &RunRecord) -> bool {
    let mut tx = db.pool.begin().await.unwrap();
    lock_thread(&mut tx, db).await;
    let cancelled = cancel_locked_thread_run(&mut tx, &run.run_id, &db.thread, &db.space, &db.bot)
        .await
        .unwrap();
    if cancelled {
        append_cancellation_event(&mut tx, &db.thread, &db.bot, &run.run_id, json!({}))
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    cancelled
}

async fn wait_for_blocked_writers(db: &Fixture, gate_pid: i32, two: bool) {
    tokio::time::timeout(LOCK_TIMEOUT, async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT FROM pg_stat_activity first_writer
                     WHERE $1 = ANY(pg_blocking_pids(first_writer.pid))
                       AND (NOT $2 OR EXISTS (
                           SELECT FROM pg_stat_activity second_writer
                           WHERE first_writer.pid = ANY(pg_blocking_pids(second_writer.pid)))))",
            )
            .bind(gate_pid)
            .bind(two)
            .fetch_one(&db.pool)
            .await
            .unwrap();
            if blocked {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("writers are waiting in lock order");
}

async fn has_canonical(db: &Fixture, run: &RunRecord) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT FROM runs WHERE id = $1)")
        .bind(&run.run_id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[derive(PartialEq, sqlx::FromRow)]
struct Snapshot {
    mirror: Value,
    run: Value,
    task: Value,
    attempts: Value,
}

async fn snapshot(db: &Fixture, run: &RunRecord) -> Snapshot {
    sqlx::query_as(
        r#"SELECT to_jsonb(w) AS mirror, to_jsonb(r) AS run, to_jsonb(t) AS task,
                  COALESCE((SELECT jsonb_agg(to_jsonb(a) ORDER BY a.fence)
                            FROM attempts a WHERE a."runId" = r.id), '[]'::jsonb) AS attempts
           FROM runs r JOIN public.rakazo_runs w ON w.run_id = r.id
           JOIN tasks t ON t.id = r."taskId"
           WHERE r.id = $1"#,
    )
    .bind(&run.run_id)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

fn assert_status(snapshot: &Snapshot, run: RunStatus, task: RunStatus) {
    assert_eq!(snapshot.mirror["status"], status_str(run));
    assert_eq!(snapshot.run["status"], status_str(run));
    assert_eq!(snapshot.task["status"], status_str(task));
}

fn terminal_events(copy: &Value) -> Vec<&str> {
    copy["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|event| event["kind"].as_str())
        .filter(|kind| matches!(*kind, "done" | "error" | "cancelled"))
        .collect()
}
