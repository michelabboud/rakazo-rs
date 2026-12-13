use std::sync::Arc;
use std::time::Duration;

use rakazo_adapters::{AbortSignal, AgentRuntimeEvent, ScriptedAsk, ScriptedTurn};
use rakazo_contracts::ids::RunStatus;
use rakazo_db::public_tasks::TASK_FAILURE_MESSAGE;
use rakazo_db::{ClaimedJob, Job, PgJobQueue};
use rakazo_worker::dispatch::{
    HandlerOutcome, JobContext, RUN_CONTINUE_TASK, run_continue_handler,
};
use rakazo_worker::messaging_delivery::reply_job_key;
use rakazo_worker::queue::WorkerQueue;
use rakazo_worker::run_failure::reconcile_abandoned_runs;
use rakazo_worker::run_store::{RunRecord, RunStore, ensure_run_schema, status_str};
use rakazo_worker::runtime::WorkerRuntime;
use rakazo_worker::telemetry::NoopSpanExporter;
use serde_json::json;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

struct Fixture {
    id: String,
    pool: PgPool,
    queue: PgJobQueue,
}

impl Fixture {
    async fn new() -> Self {
        let url = std::env::var("TEST_DATABASE_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
            .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
        let pool = PgPool::connect(&url)
            .await
            .expect("connect TEST_DATABASE_URL");
        let queue = PgJobQueue::new(pool.clone());
        queue.migrate().await.unwrap();
        ensure_run_schema(&pool).await.unwrap();
        let mut unique = [0; 16];
        getrandom::fill(&mut unique).expect("fixture entropy");
        let id = format!("run_fixture_{:032x}", u128::from_ne_bytes(unique));
        Self { id, pool, queue }
    }

    async fn cleanup(&self) {
        sqlx::query(
            "DELETE FROM public.rakazo_jobs WHERE payload->>'runId' IN
             (SELECT run_id FROM public.rakazo_runs WHERE thread_id = $1)",
        )
        .bind(&self.id)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM public.rakazo_runs WHERE thread_id = $1")
            .bind(&self.id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn run(&self, suffix: &str) -> String {
        let run_id = format!("{}_{}", self.id, suffix);
        let record = RunRecord::new(&run_id, "fixture_bot", &self.id, "fixture input");
        RunStore::pg(self.pool.clone())
            .create(record)
            .await
            .unwrap();
        run_id
    }

    async fn follow_up(&self, first: &str, second: &str) {
        sqlx::query(
            "UPDATE public.rakazo_runs SET space_id = $3, user_id = $3,
                 trigger = 'api', task_id = $1,
                 created_at = CASE WHEN run_id = $1 THEN '2000-01-01'::timestamptz
                                   ELSE '2000-01-02'::timestamptz END
             WHERE run_id IN ($1, $2)",
        )
        .bind(first)
        .bind(second)
        .bind(&self.id)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    fn job(&self, run_id: &str, task: &str) -> Job {
        Job {
            name: task.to_owned(),
            payload: json!({ "runId": run_id }),
            queue_name: None,
            available_at: Some(chrono::DateTime::UNIX_EPOCH),
            max_attempts: Some(2),
            replace_key: Some(format!("run:{run_id}")),
        }
    }

    async fn claim(&self, owner: &str) -> ClaimedJob {
        self.queue
            .claim_supported(owner, None, std::slice::from_ref(&self.id))
            .await
            .unwrap()
            .expect("fixture job is due")
    }

    fn context(&self) -> JobContext {
        JobContext {
            worker_id: self.id.clone(),
            stopping: AbortSignal::new(),
            drain: AbortSignal::new(),
            queue: Arc::new(WorkerQueue::pg(PgJobQueue::new(self.pool.clone()))),
        }
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_detached_follow_up_keeps_only_its_successor() {
    let fixture = Arc::new(Fixture::new().await);
    let test = Arc::clone(&fixture);
    let result = tokio::spawn(async move {
        let first = test.run("first").await;
        let second = test.run("second").await;
        test.follow_up(&first, &second).await;
        let job = test.job(&second, &test.id);
        test.queue.enqueue(&job).await.unwrap();
        let old = test.claim(&test.id).await;
        assert!(old.replace_key.is_some());
        test.queue.enqueue_after_claim(&job).await.unwrap();

        let store = Arc::new(RunStore::pg(test.pool.clone()));
        let handler =
            run_continue_handler(store, WorkerRuntime::scripted(), Arc::new(NoopSpanExporter));
        assert_eq!(
            handler(test.context(), old.clone()).await.unwrap(),
            HandlerOutcome::Deferred
        );

        let rows = sqlx::query_as::<_, (i64, Option<String>, i32)>(
            "SELECT id, key, attempts FROM public.rakazo_jobs WHERE payload->>'runId' = $1",
        )
        .bind(&second)
        .fetch_all(&test.pool)
        .await
        .unwrap();
        let [(id, key, attempts)] = rows.as_slice() else {
            panic!("expected one successor job, found {} jobs", rows.len());
        };
        assert_ne!(*id, old.id);
        assert_eq!(*key, job.replace_key);
        assert_eq!(*attempts, 0);
    })
    .await;
    fixture.cleanup().await;
    result.expect("verify detached follow-up");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reclaim_retries_after_run_is_handed_back() {
    let fixture = Arc::new(Fixture::new().await);
    let test = Arc::clone(&fixture);
    let result = tokio::spawn(async move {
        let run_id = test.run("handback").await;
        let store_pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with((*test.pool.connect_options()).clone())
            .await
            .unwrap();
        let store = Arc::new(RunStore::pg(store_pool.clone()));
        store.transition(&run_id, RunStatus::Leased).await.unwrap();
        store.transition(&run_id, RunStatus::Running).await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&store_pool)
            .await
            .unwrap();
        test.queue
            .enqueue(&test.job(&run_id, &test.id))
            .await
            .unwrap();
        let claim = test.claim(&test.id).await;

        let mut handback = test.pool.begin().await.unwrap();
        sqlx::query(
            "UPDATE public.rakazo_runs SET status = 'queued', fence = fence + 1
             WHERE run_id = $1",
        )
        .bind(&run_id)
        .execute(&mut *handback)
        .await
        .unwrap();
        let handler =
            run_continue_handler(store, WorkerRuntime::scripted(), Arc::new(NoopSpanExporter));
        let delivery = tokio::spawn(handler(test.context(), claim.clone()));
        // Commit the hand-back once the reclaim has read the old fence.
        tokio::time::timeout(Duration::from_secs(30), async {
            while !sqlx::query_scalar::<_, bool>("SELECT cardinality(pg_blocking_pids($1)) > 0")
                .bind(pid)
                .fetch_one(&test.pool)
                .await
                .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("reclaim waits for the run row");
        handback.commit().await.unwrap();
        let outcome = delivery.await.unwrap().unwrap();
        let HandlerOutcome::Retry { delay_secs } = outcome else {
            panic!("expected redelivery, got {outcome:?}");
        };
        assert!(test.queue.nack(&claim, delay_secs).await.unwrap());
        sqlx::query("UPDATE public.rakazo_jobs SET run_at = $2 WHERE id = $1")
            .bind(claim.id)
            .bind(chrono::DateTime::UNIX_EPOCH)
            .execute(&test.pool)
            .await
            .unwrap();
        assert_eq!(test.claim("replacement").await.id, claim.id);
    })
    .await;
    fixture.cleanup().await;
    result.expect("verify hand-back redelivery");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sweep_settles_only_abandoned_runs_and_unblocks_follow_up() {
    let fixture = Arc::new(Fixture::new().await);
    let test = Arc::clone(&fixture);
    let result = tokio::spawn(check_sweep(test)).await;
    fixture.cleanup().await;
    result.expect("verify abandoned run sweep");
}

async fn check_sweep(test: Arc<Fixture>) {
    let store = Arc::new(RunStore::pg(test.pool.clone()));
    let exhausted = test.run("exhausted").await;
    let missing = test.run("missing").await;
    let detached = test.run("detached").await;
    let recent = test.run("recent").await;
    let leased = test.run("live_lease").await;
    let waiting = test.run("waiting_input").await;
    let takeover = test.run("waiting_takeover").await;
    let finishing = test.run("finishing").await;
    let follow_up = test.run("follow_up").await;
    store
        .create(
            RunRecord::new(&follow_up, "fixture_bot", &test.id, "fixture input").with_script(vec![
                ScriptedTurn {
                    ask: Some(ScriptedAsk {
                        text: "fixture question".to_owned(),
                        detail: None,
                        actions: None,
                    }),
                    ..Default::default()
                },
            ]),
        )
        .await
        .unwrap();
    test.follow_up(&exhausted, &follow_up).await;

    const FENCE: i64 = 7;
    for (run_id, status) in [
        (&exhausted, RunStatus::Leased),
        (&missing, RunStatus::Queued),
        (&detached, RunStatus::Running),
        (&leased, RunStatus::Running),
        (&waiting, RunStatus::WaitingInput),
        (&takeover, RunStatus::WaitingTakeover),
        (&finishing, RunStatus::Running),
    ] {
        sqlx::query(
            "UPDATE public.rakazo_runs SET status = $2, status_history = jsonb_build_array($2::text),
                 fence = $3, updated_at = $4 WHERE run_id = $1",
        )
        .bind(run_id)
        .bind(status_str(status))
        .bind(FENCE)
        .bind(chrono::DateTime::UNIX_EPOCH)
        .execute(&test.pool)
        .await
        .unwrap();
    }

    for run_id in [&exhausted, &detached, &leased] {
        let job = test.job(run_id, RUN_CONTINUE_TASK);
        test.queue.enqueue(&job).await.unwrap();
        // Seed the last claim by key so the test only picks up its own jobs.
        let old_id: i64 = sqlx::query_scalar(
            "UPDATE public.rakazo_jobs SET attempts = max_attempts, locked_by = $2,
                 locked_at = CASE WHEN $3 THEN statement_timestamp() ELSE $4 END
             WHERE key = $1 RETURNING id",
        )
        .bind(&job.replace_key)
        .bind(&test.id)
        .bind(run_id != &exhausted)
        .bind(chrono::DateTime::UNIX_EPOCH)
        .fetch_one(&test.pool)
        .await
        .unwrap();
        if run_id == &detached {
            test.queue.enqueue_after_claim(&job).await.unwrap();
            sqlx::query(
                "UPDATE public.rakazo_jobs SET locked_at = $2 WHERE id = $1 AND key IS NULL",
            )
            .bind(old_id)
            .bind(chrono::DateTime::UNIX_EPOCH)
            .execute(&test.pool)
            .await
            .unwrap();
        } else if run_id == &leased {
            sqlx::query("UPDATE public.rakazo_jobs SET key = NULL WHERE id = $1")
                .bind(old_id)
                .execute(&test.pool)
                .await
                .unwrap();
        }
    }

    let handler = run_continue_handler(
        Arc::clone(&store),
        WorkerRuntime::scripted(),
        Arc::new(NoopSpanExporter),
    );
    // Use a fixture task name to route only this follow-up to the handler.
    test.queue
        .enqueue(&test.job(&follow_up, &test.id))
        .await
        .unwrap();
    let claim = test.claim(&test.id).await;
    assert_eq!(
        handler(test.context(), claim.clone()).await.unwrap(),
        HandlerOutcome::Deferred
    );

    let mut settlement = test.pool.begin().await.unwrap();
    sqlx::query(
        "UPDATE public.rakazo_runs SET status = 'completed', fence = fence + 1
         WHERE run_id = $1",
    )
    .bind(&finishing)
    .execute(&mut *settlement)
    .await
    .unwrap();
    let (left, right) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(
            reconcile_abandoned_runs(&test.pool),
            reconcile_abandoned_runs(&test.pool)
        )
    })
    .await
    .expect("sweepers finish while another worker settles its run");
    left.unwrap();
    right.unwrap();
    settlement.commit().await.unwrap();

    for (run_id, previous) in [
        (&exhausted, RunStatus::Leased),
        (&missing, RunStatus::Queued),
    ] {
        let record = store.get(run_id).await.unwrap().unwrap();
        assert_eq!(record.status, RunStatus::Failed);
        assert_eq!(record.status_history, [previous, RunStatus::Failed]);
        assert_eq!(record.fence, FENCE + 1);
        let [event] = record.events.as_slice() else {
            panic!("expected one terminal event");
        };
        assert_eq!(event.kind, "error");
        assert_eq!(
            event.payload,
            json!({"type": "error", "message": TASK_FAILURE_MESSAGE})
        );
        assert!(
            !store
                .record_event_fenced(run_id, &AgentRuntimeEvent::Turn, FENCE)
                .await
                .unwrap()
        );
        let reply_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM public.rakazo_jobs WHERE key = $1")
                .bind(reply_job_key(run_id))
                .fetch_one(&test.pool)
                .await
                .unwrap();
        assert_eq!(reply_count, 1);
    }

    for (run_id, status) in [
        (&detached, RunStatus::Running),
        (&recent, RunStatus::Queued),
        (&leased, RunStatus::Running),
        (&waiting, RunStatus::WaitingInput),
        (&takeover, RunStatus::WaitingTakeover),
        (&finishing, RunStatus::Completed),
    ] {
        assert_eq!(store.status(run_id).await.unwrap(), Some(status));
    }

    sqlx::query("UPDATE public.rakazo_jobs SET run_at = $2 WHERE id = $1")
        .bind(claim.id)
        .bind(chrono::DateTime::UNIX_EPOCH)
        .execute(&test.pool)
        .await
        .unwrap();
    let redelivered = test.claim(&test.id).await;
    assert_eq!(redelivered.id, claim.id);
    assert_eq!(
        handler(test.context(), redelivered.clone()).await.unwrap(),
        HandlerOutcome::Ack
    );
    assert!(test.queue.ack(&redelivered).await.unwrap());
    assert_eq!(
        store.status(&follow_up).await.unwrap(),
        Some(RunStatus::WaitingInput)
    );
}
