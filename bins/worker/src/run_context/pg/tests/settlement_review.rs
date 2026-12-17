use rakazo_adapters::AgentRuntimeEvent;
use rakazo_db::public_tasks::TASK_FAILURE_MESSAGE;

use super::*;

#[path = "settlement_recovery.rs"]
mod recovery;

const FOREIGN: &str = "typescript:fixture";
const SAFE_ERROR: &str = "The model provider returned HTTP 500.";
const UNSAFE_ERROR: &str = "unfiltered provider diagnostics";

async fn set_foreign_lease(db: &Fixture, run: &RunRecord, live: bool) {
    sqlx::query(
        r#"UPDATE runs SET status = 'running', "leaseOwner" = $2,
                  "leaseFence" = "leaseFence" + 1,
                  "leaseExpiresAt" = CASE WHEN $3 THEN clock_timestamp() + interval '1 hour'
                                         ELSE clock_timestamp() - interval '1 hour' END,
                  "computerUseStartedAt" = clock_timestamp()
           WHERE id = $1"#,
    )
    .bind(&run.run_id)
    .bind(FOREIGN)
    .bind(live)
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn age_copy(db: &Fixture, run: &RunRecord, to: RunStatus) {
    sqlx::query("UPDATE public.rakazo_runs SET status = $2, updated_at = $3 WHERE run_id = $1")
        .bind(&run.run_id)
        .bind(status_str(to))
        .bind(DateTime::<Utc>::UNIX_EPOCH)
        .execute(&db.pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_foreign_takeover_rejects_stale_writes_and_allows_explicit_stop() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "takeover").await;
        let store = PgRunStore::new(db.pool.clone());
        let fence = claim(&store, &run, run.fence).await;
        sqlx::query(r#"UPDATE runs SET "leaseExpiresAt" = $2 WHERE id = $1"#)
            .bind(&run.run_id)
            .bind(baseline(0))
            .execute(&db.pool)
            .await
            .unwrap();
        set_foreign_lease(&db, &run, true).await;
        let before = snapshot(&db, &run).await;
        assert_eq!(before.mirror["canonical_lease_fence"], 1);

        assert!(!complete(&db, &run, fence).await);
        assert!(!store.touch_fenced(&run.run_id, fence).await.unwrap());
        for to in [
            RunStatus::Queued,
            RunStatus::WaitingInput,
            RunStatus::WaitingTakeover,
            RunStatus::Cancelled,
        ] {
            assert!(
                !store
                    .transition_fenced(&run.run_id, to, fence)
                    .await
                    .unwrap()
            );
        }
        assert!(
            !store
                .record_event_fenced(&run.run_id, &AgentRuntimeEvent::Turn, fence)
                .await
                .unwrap()
        );
        assert!(
            !crate::run_failure::fail_run(&RunStore::Pg(store), &run.run_id, fence, SAFE_ERROR,)
                .await
                .unwrap()
        );
        assert!(before == snapshot(&db, &run).await);

        assert!(cancel(&db, &run).await);
        assert_status(
            &snapshot(&db, &run).await,
            RunStatus::Cancelled,
            RunStatus::Cancelled,
        );
    })
    .await;
}

async fn enqueue_delivery(db: &Fixture, run: &RunRecord) -> (PgJobQueue, rakazo_db::ClaimedJob) {
    let queue = PgJobQueue::new(db.pool.clone());
    let queue_name = db.id("review_queue");
    queue
        .enqueue(&Job {
            name: RUN_CONTINUE_TASK.into(),
            payload: json!({"runId": run.run_id}),
            queue_name: Some(queue_name.clone()),
            available_at: Some(baseline(0)),
            max_attempts: Some(1),
            replace_key: Some(format!("run:{}", run.run_id)),
        })
        .await
        .unwrap();
    let job = queue
        .claim(WORKER, Some(&queue_name))
        .await
        .unwrap()
        .unwrap();
    (queue, job)
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_defers_live_foreign_lease_without_charging_delivery_attempt() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "defer_foreign").await;
        let store = PgRunStore::new(db.pool.clone());
        let (queue, job) = enqueue_delivery(&db, &run).await;
        set_foreign_lease(&db, &run, true).await;
        let live = snapshot(&db, &run).await;
        let handler = run_continue_handler(
            Arc::new(RunStore::Pg(store.clone())),
            WorkerRuntime::scripted(),
            Arc::new(NoopSpanExporter),
        );
        let context = JobContext {
            worker_id: WORKER.into(),
            stopping: AbortSignal::new(),
            drain: AbortSignal::new(),
            queue: Arc::new(WorkerQueue::pg(PgJobQueue::new(db.pool.clone()))),
        };
        assert_eq!(
            handler(context, job.clone()).await.unwrap(),
            HandlerOutcome::Deferred
        );
        assert!(live == snapshot(&db, &run).await);
        let deferred: bool = sqlx::query_scalar(
            "SELECT attempts = 0 AND locked_by IS NULL AND run_at > clock_timestamp()
             FROM public.rakazo_jobs WHERE id = $1",
        )
        .bind(job.id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(deferred);

        set_foreign_lease(&db, &run, false).await;
        sqlx::query("UPDATE public.rakazo_jobs SET run_at = $2 WHERE id = $1")
            .bind(job.id)
            .bind(baseline(0))
            .execute(&db.pool)
            .await
            .unwrap();
        let next = queue
            .claim("replacement", job.queue_name.as_deref())
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .claim_fenced(&run.run_id, run.fence, "replacement", Some(&next))
                .await
                .unwrap()
                .is_some()
        );
        let running = snapshot(&db, &run).await;
        assert_eq!(running.run["leaseOwner"], "replacement");
        assert_eq!(
            running.mirror["canonical_lease_fence"],
            running.run["leaseFence"]
        );
        assert!(running.run["computerUseStartedAt"].is_null());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_predeployment_null_fence_requires_the_delivery_owner() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "legacy_owner").await;
        let store = PgRunStore::new(db.pool.clone());
        let (_, job) = enqueue_delivery(&db, &run).await;
        let fence = store
            .claim_fenced(&run.run_id, run.fence, WORKER, Some(&job))
            .await
            .unwrap()
            .unwrap();
        sqlx::query("UPDATE public.rakazo_runs SET canonical_lease_fence = NULL WHERE run_id = $1")
            .bind(&run.run_id)
            .execute(&db.pool)
            .await
            .unwrap();
        assert!(store.touch(&run.run_id, fence, Some(&job)).await.unwrap());
        assert!(
            store
                .record_event_fenced(&run.run_id, &AgentRuntimeEvent::Turn, fence)
                .await
                .unwrap()
        );

        set_foreign_lease(&db, &run, true).await;
        let before = snapshot(&db, &run).await;
        assert!(!store.touch(&run.run_id, fence, Some(&job)).await.unwrap());
        assert!(
            !store
                .record_event_fenced(&run.run_id, &AgentRuntimeEvent::Turn, fence)
                .await
                .unwrap()
        );
        assert!(!complete(&db, &run, fence).await);
        assert!(before == snapshot(&db, &run).await);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_sweep_requeues_only_expired_foreign_work_and_repair_leaves_it_alone() {
    with_fixture(|db| async move {
        for live in [true, false] {
            let run = paired_run(
                &db,
                if live {
                    "live_foreign"
                } else {
                    "expired_foreign"
                },
            )
            .await;
            let store = PgRunStore::new(db.pool.clone());
            let fence = claim(&store, &run, run.fence).await;
            set_foreign_lease(&db, &run, live).await;
            age_copy(&db, &run, RunStatus::Running).await;
            let active = snapshot(&db, &run).await;
            assert_eq!(
                crate::run_failure::settle_abandoned_run(&db.pool, &run.run_id, fence)
                    .await
                    .unwrap(),
                !live
            );
            assert!(active == snapshot(&db, &run).await);
            assert_eq!(recovery::delivery_count(&db, &run).await, i64::from(!live));
            age_copy(&db, &run, RunStatus::Failed).await;
            let terminal = snapshot(&db, &run).await;
            repair_terminal_runs(&db.pool).await.unwrap();
            assert!(terminal == snapshot(&db, &run).await);
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_repairs_failed_copies_and_only_their_remembered_attempts() {
    with_fixture(|db| async move {
        for (suffix, message, expected) in [
            ("safe_error", SAFE_ERROR, SAFE_ERROR),
            ("unsafe_error", UNSAFE_ERROR, TASK_FAILURE_MESSAGE),
        ] {
            let run = paired_run(&db, suffix).await;
            let store = PgRunStore::new(db.pool.clone());
            let fence = claim(&store, &run, run.fence).await;
            store
                .record_error_fenced(&run.run_id, SAFE_ERROR, fence)
                .await
                .unwrap();
            store
                .record_error_fenced(&run.run_id, message, fence)
                .await
                .unwrap();
            sqlx::query(r#"UPDATE runs SET "leaseExpiresAt" = $2 WHERE id = $1"#)
                .bind(&run.run_id)
                .bind(baseline(0))
                .execute(&db.pool)
                .await
                .unwrap();
            sqlx::query(
                r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt")
                   VALUES ($1, $2, 0, 'running', $3)"#,
            )
            .bind(db.id(suffix))
            .bind(&run.run_id)
            .bind(baseline(0))
            .execute(&db.pool)
            .await
            .unwrap();
            age_copy(&db, &run, RunStatus::Failed).await;

            repair_terminal_runs(&db.pool).await.unwrap();
            let repaired = snapshot(&db, &run).await;
            assert_status(&repaired, RunStatus::Failed, RunStatus::Failed);
            assert_eq!(repaired.run["error"], expected);
            assert_eq!(repaired.attempts[0]["status"], "running");
            assert_eq!(repaired.attempts[1]["status"], "failed");
            assert_eq!(repaired.attempts[1]["error"], expected);
            assert_eq!(
                repaired.attempts[1]["finishedAt"],
                repaired.run["completedAt"]
            );
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_repairs_parked_copies_of_final_canonical_runs() {
    with_fixture(|db| async move {
        for (suffix, state) in [
            ("input", RunStatus::WaitingInput),
            ("takeover", RunStatus::WaitingTakeover),
            ("queued", RunStatus::Queued),
        ] {
            let run = paired_run(&db, suffix).await;
            age_copy(&db, &run, state).await;
            sqlx::query("UPDATE runs SET status = 'completed' WHERE id = $1")
                .bind(&run.run_id)
                .execute(&db.pool)
                .await
                .unwrap();
            let before = snapshot(&db, &run).await;
            if state == RunStatus::Queued {
                let (queue, delivery) = enqueue_delivery(&db, &run).await;
                repair_terminal_runs(&db.pool).await.unwrap();
                assert!(before == snapshot(&db, &run).await);
                assert!(queue.ack(&delivery).await.unwrap());
            }
            repair_terminal_runs(&db.pool).await.unwrap();
            let after = snapshot(&db, &run).await;
            assert_eq!(after.mirror["status"], "completed");
            assert_eq!(after.run, before.run);
            assert_eq!(after.task, before.task);
        }
    })
    .await;
}

async fn broken_pairs(db: &Fixture, prefix: &str, state: RunStatus) -> Vec<RunRecord> {
    let mut rows = Vec::new();
    // A full batch plus one proves the remaining bad row cannot mask a healthy one.
    for index in 0..=100 {
        let row = paired_run(db, &format!("{prefix}_{index:03}")).await;
        if index % 2 == 0 {
            sqlx::query("UPDATE public.rakazo_runs SET bot_id = 'mismatched' WHERE run_id = $1")
                .bind(&row.run_id)
                .execute(&db.pool)
                .await
                .unwrap();
        } else {
            sqlx::query(r#"UPDATE tasks SET "threadId" = 'mismatched' WHERE id = $1"#)
                .bind(&row.run_id)
                .execute(&db.pool)
                .await
                .unwrap();
        }
        rows.push(row);
    }
    let ids: Vec<_> = rows.iter().map(|run| run.run_id.as_str()).collect();
    sqlx::query(
        "UPDATE public.rakazo_runs SET status = $2, updated_at = '1900-01-01'
         WHERE run_id = ANY($1)",
    )
    .bind(ids)
    .bind(status_str(state))
    .execute(&db.pool)
    .await
    .unwrap();
    rows
}

async fn assert_mismatches_failed_once(db: &Fixture, rows: &[RunRecord]) {
    for run in rows {
        let row = snapshot(db, run).await;
        assert_eq!(row.mirror["status"], "failed");
        assert_eq!(row.run["status"], "queued");
        assert_eq!(row.task["status"], "queued");
        assert_eq!(terminal_events(&row.mirror), ["error"]);
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_sweep_progresses_past_a_full_batch_of_broken_pairs() {
    with_fixture(|db| async move {
        let broken = broken_pairs(&db, "sweep_bad", RunStatus::Queued).await;
        let healthy = paired_run(&db, "sweep_healthy").await;
        sqlx::query("UPDATE public.rakazo_runs SET updated_at = '1900-01-02' WHERE run_id = $1")
            .bind(&healthy.run_id)
            .execute(&db.pool)
            .await
            .unwrap();

        for _ in 0..3 {
            crate::run_failure::reconcile_abandoned_runs(&db.pool)
                .await
                .unwrap();
        }
        assert_mismatches_failed_once(&db, &broken).await;
        assert_status(
            &snapshot(&db, &healthy).await,
            RunStatus::Failed,
            RunStatus::Failed,
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_repair_progresses_past_a_full_batch_of_broken_pairs() {
    with_fixture(|db| async move {
        let broken = broken_pairs(&db, "repair_bad", RunStatus::Completed).await;
        let healthy = paired_run(&db, "repair_healthy").await;
        age_copy(&db, &healthy, RunStatus::Completed).await;

        for _ in 0..3 {
            repair_terminal_runs(&db.pool).await.unwrap();
        }
        assert_mismatches_failed_once(&db, &broken).await;
        assert_status(
            &snapshot(&db, &healthy).await,
            RunStatus::Completed,
            RunStatus::Completed,
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_repair_skips_a_canonical_row_being_claimed() {
    with_fixture(|db| async move {
        let run = paired_run(&db, "repair_race").await;
        age_copy(&db, &run, RunStatus::Completed).await;
        let mut worker = db.pool.begin().await.unwrap();
        sqlx::query(
            r#"UPDATE runs SET status = 'running', "leaseOwner" = $2, "leaseFence" = 1,
                      "leaseExpiresAt" = clock_timestamp() + interval '1 hour'
               WHERE id = $1"#,
        )
        .bind(&run.run_id)
        .bind(FOREIGN)
        .execute(&mut *worker)
        .await
        .unwrap();

        tokio::time::timeout(LOCK_TIMEOUT, repair_terminal_runs(&db.pool))
            .await
            .expect("repair skips the locked canonical row")
            .unwrap();
        worker.commit().await.unwrap();
        let before = snapshot(&db, &run).await;
        repair_terminal_runs(&db.pool).await.unwrap();
        assert!(before == snapshot(&db, &run).await);
        assert_eq!(before.run["leaseOwner"], FOREIGN);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_worker_pool_sets_and_verifies_the_restricted_login_context() {
    use sqlx::{AssertSqlSafe, ConnectOptions, postgres::PgConnectOptions};

    let options: PgConnectOptions = std::env::var("TEST_DATABASE_URL")
        .expect("requires TEST_DATABASE_URL")
        .parse()
        .unwrap();
    let admin = PgPool::connect_with(options.clone().disable_statement_logging())
        .await
        .unwrap();
    let schema: String =
        sqlx::query_scalar("SELECT 'worker_rls_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    let role = format!("{schema}_login");
    let password: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(&admin)
        .await
        .unwrap();
    sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE SCHEMA {schema};
         CREATE ROLE {role} LOGIN PASSWORD '{password}';
         ALTER ROLE {role} SET search_path TO {schema};
         GRANT USAGE ON SCHEMA {schema}, public TO {role};"
    )))
    .execute(&admin)
    .await
    .unwrap();

    let url = options
        .clone()
        .username(&role)
        .password(&password)
        .to_url_lossy();
    let result = AssertUnwindSafe(async {
        let owner = PgPool::connect_with(options.options([("search_path", schema.as_str())]))
            .await.unwrap();
        // Before installing the canonical schema, a legacy database needs no bypass function.
        crate::queue::connect_pool(url.as_str(), 1).await.unwrap().close().await;
        rakazo_db::migrate_all(&owner).await.unwrap();
        crate::run_store::ensure_run_schema(&owner).await.unwrap();
        PgJobQueue::new(owner.clone()).migrate().await.unwrap();
        let db = Fixture::seed(owner.clone()).await;
        let checked = AssertUnwindSafe(async {
            let run = paired_run(&db, "rls").await;
            sqlx::raw_sql(AssertSqlSafe(format!(
                r#"GRANT SELECT, UPDATE ON public.rakazo_runs TO {role};
                   GRANT SELECT, UPDATE ON threads, runs, tasks TO {role};
                   GRANT SELECT, INSERT, UPDATE ON attempts TO {role};
                   CREATE TABLE bypass_keys (login name PRIMARY KEY, digest bytea);
                   CREATE FUNCTION app_rls_bypass() RETURNS boolean
                     LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
                     SELECT current_setting('app.rls_bypass', true) = 'on' AND EXISTS (
                       SELECT FROM {schema}.bypass_keys WHERE login = session_user
                       AND digest = sha256(convert_to(current_setting('app.rls_bypass_key', true), 'UTF8')))
                     $$;
                   ALTER TABLE runs ENABLE ROW LEVEL SECURITY;
                   ALTER TABLE tasks ENABLE ROW LEVEL SECURITY;
                   ALTER TABLE attempts ENABLE ROW LEVEL SECURITY;
                   CREATE POLICY runs_tenant ON runs USING ("spaceId" = current_setting('app.space_id', true));
                   CREATE POLICY tasks_tenant ON tasks USING ("spaceId" = current_setting('app.space_id', true));
                   CREATE POLICY runs_system ON runs USING ((SELECT app_rls_bypass()));
                   CREATE POLICY tasks_system ON tasks USING ((SELECT app_rls_bypass()));
                   CREATE POLICY attempts_system ON attempts USING ((SELECT app_rls_bypass()));"#
            ))).execute(&owner).await.unwrap();
            let set_key = |key: String| {
                sqlx::query(
                    "INSERT INTO bypass_keys (login, digest) VALUES ($1, sha256(convert_to($2, 'UTF8')))
                     ON CONFLICT (login) DO UPDATE SET digest = EXCLUDED.digest",
                ).bind(&role).bind(key).execute(&owner)
            };
            set_key("different fixture key".into()).await.unwrap();
            let raw = PgPool::connect(url.as_str()).await.unwrap();
            assert!(sqlx::query_scalar::<_, bool>("SELECT row_security_active('runs')")
                .fetch_one(&raw).await.unwrap());
            let hidden: i64 = sqlx::query_scalar("SELECT count(*) FROM runs").fetch_one(&raw).await.unwrap();
            assert_eq!(hidden, 0);
            raw.close().await;
            let error = crate::queue::connect_pool(url.as_str(), 2).await.unwrap_err();
            assert!(matches!(error, crate::queue::QueueError::RowSecurityBlocked));
            assert!(!error.to_string().contains(&password));
            set_key(rakazo_db::rls_bypass_key(Some(url.as_str()))).await.unwrap();

            sqlx::query("DROP POLICY runs_system ON runs").execute(&owner).await.unwrap();
            let missing_policy = crate::queue::connect_pool(url.as_str(), 2).await.unwrap_err();
            assert!(matches!(missing_policy, crate::queue::QueueError::RowSecurityBlocked));
            sqlx::query("CREATE POLICY runs_system ON runs USING ((SELECT app_rls_bypass()))")
                .execute(&owner).await.unwrap();

            let pool = crate::queue::connect_pool(url.as_str(), 2).await.unwrap();
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SELECT set_config('app.rls_bypass', 'off', true)")
                .execute(&mut *tx).await.unwrap();
            let hidden: i64 = sqlx::query_scalar("SELECT count(*) FROM runs").fetch_one(&mut *tx).await.unwrap();
            assert_eq!(hidden, 0);
            let mut second = pool.acquire().await.unwrap();
            assert!(sqlx::query_scalar::<_, bool>("SELECT app_rls_bypass()").fetch_one(&mut *second).await.unwrap());
            tx.commit().await.unwrap();
            let mut restored = pool.acquire().await.unwrap();
            assert!(sqlx::query_scalar::<_, bool>("SELECT app_rls_bypass()").fetch_one(&mut *restored).await.unwrap());
            drop((restored, second));

            pool.close().await;

            let config = crate::config::WorkerConfig::from_get(&|key| {
                (key == "DATABASE_URL").then(|| url.as_str().to_owned())
            }).unwrap();
            let (_, store) = crate::dispatch::build_queue_and_run_store(&config).await.unwrap();
            let RunStore::Pg(store) = &*store else { panic!("expected PostgreSQL store") };
            let before = snapshot(&db, &run).await;
            set_key("different fixture key".into()).await.unwrap();
            assert!(store.claim_fenced(&run.run_id, run.fence, WORKER, None).await.is_err());
            assert!(before == snapshot(&db, &run).await);
            set_key(rakazo_db::rls_bypass_key(Some(url.as_str()))).await.unwrap();
            let fence = claim(store, &run, run.fence).await;
            assert!(store.transition_fenced(&run.run_id, RunStatus::Completed, fence).await.unwrap());
            assert_status(&snapshot(&db, &run).await, RunStatus::Completed, RunStatus::Completed);
        }).catch_unwind().await;
        db.cleanup().await;
        owner.close().await;
        checked
    }).catch_unwind().await;
    sqlx::raw_sql(AssertSqlSafe(format!(
        "DROP SCHEMA {schema} CASCADE; DROP OWNED BY {role}; DROP ROLE {role};"
    )))
    .execute(&admin)
    .await
    .unwrap();
    match result {
        Ok(Ok(())) => {}
        Ok(Err(payload)) | Err(payload) => resume_unwind(payload),
    }
}
