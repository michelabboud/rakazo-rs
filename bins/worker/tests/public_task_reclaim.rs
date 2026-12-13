//! A reclaimed run keeps its event history and projects its current attempt.

use chrono::Utc;
use rakazo_adapters::{AbortSignal, AgentRuntimeEvent, ScriptedAsk, ScriptedTurn};
use rakazo_contracts::ids::RunStatus;
use rakazo_db::public_tasks::RUN_ATTEMPT_RESET_EVENT;
use rakazo_db::{Job, PgJobQueue};
use rakazo_worker::dispatch::{HandlerOutcome, JobContext, run_continue_handler};
use rakazo_worker::queue::WorkerQueue;
use rakazo_worker::run_store::{PgRunStore, RunRecord, RunStore};
use rakazo_worker::runtime::WorkerRuntime;
use rakazo_worker::telemetry::NoopSpanExporter;
use sqlx::PgPool;
use std::sync::Arc;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_run_reclaim_marks_new_attempt() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPool::connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    let store = PgRunStore::new(pool.clone());
    store.ensure_schema().await.expect("install run schema");
    let run_id = format!(
        "task_reclaim_{}_{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().expect("fixture timestamp"),
    );
    let fixture_id = run_id.clone();
    let result = tokio::spawn(async move {
        let run_id = fixture_id;
        store
            .create(RunRecord::new(
                &run_id,
                "fixture_bot",
                "fixture_chat",
                "fixture input",
            ))
            .await
            .expect("seed run");
        store.transition(&run_id, RunStatus::Leased).await.unwrap();
        store.transition(&run_id, RunStatus::Running).await.unwrap();
        let fence = store.get(&run_id).await.unwrap().unwrap().fence;
        let event = AgentRuntimeEvent::text("fixture output".to_owned());
        assert!(
            store
                .record_event_fenced(&run_id, &event, fence)
                .await
                .unwrap()
        );
        let next_fence = store
            .bump_fence(&run_id, fence)
            .await
            .unwrap()
            .expect("reclaim");
        assert!(
            !store
                .record_event_fenced(&run_id, &event, fence)
                .await
                .unwrap()
        );
        assert!(
            store
                .record_event_fenced(&run_id, &event, next_fence)
                .await
                .unwrap()
        );
        let events = store.get(&run_id).await.unwrap().unwrap().events;
        let kinds: Vec<_> = events.iter().map(|event| event.kind.as_str()).collect();
        assert_eq!(kinds, ["text", RUN_ATTEMPT_RESET_EVENT, "text"]);
        assert_eq!(events[1].seq, 1);
    })
    .await;
    sqlx::query("DELETE FROM public.rakazo_runs WHERE run_id = $1")
        .bind(&run_id)
        .execute(&pool)
        .await
        .expect("remove fixture run");
    result.expect("verify reclaimed run");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_public_follow_up_waits_for_earlier_turn() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPool::connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    PgRunStore::new(pool.clone()).ensure_schema().await.unwrap();
    let pg_queue = PgJobQueue::new(pool.clone());
    pg_queue.migrate().await.unwrap();
    let fixture = format!(
        "follow_up_{}_{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap()
    );
    let result = tokio::spawn(follow_up_claims(pool.clone(), pg_queue, fixture.clone())).await;
    sqlx::query(
        "DELETE FROM public.rakazo_jobs WHERE payload->>'runId' IN
         (SELECT run_id FROM public.rakazo_runs WHERE thread_id = $1)",
    )
    .bind(&fixture)
    .execute(&pool)
    .await
    .expect("remove fixture jobs");
    sqlx::query("DELETE FROM public.rakazo_runs WHERE thread_id = $1")
        .bind(&fixture)
        .execute(&pool)
        .await
        .expect("remove fixture runs");
    result.expect("verify follow-up order");
}

async fn follow_up_claims(pool: PgPool, pg_queue: PgJobQueue, fixture: String) {
    const RETRY_DELAY: i64 = 300;
    let queue = Arc::new(WorkerQueue::pg(pg_queue));
    let store = Arc::new(RunStore::pg(pool.clone()));
    let handler = run_continue_handler(
        store.clone(),
        WorkerRuntime::scripted(),
        Arc::new(NoopSpanExporter),
    );
    let context = JobContext {
        worker_id: format!("{fixture}_second"),
        stopping: AbortSignal::new(),
        drain: AbortSignal::new(),
        queue: queue.clone(),
    };
    let supported = [fixture.clone()];
    let first_worker = format!("{fixture}_first");
    for (case, settled) in [
        RunStatus::Completed,
        RunStatus::Failed,
        RunStatus::WaitingInput,
        RunStatus::WaitingTakeover,
        RunStatus::Cancelled,
    ]
    .into_iter()
    .enumerate()
    {
        let first = format!("{fixture}_{case}_first");
        let second = format!("{fixture}_{case}_second");
        for run_id in [&first, &second] {
            let record = RunRecord::new(run_id, "fixture_bot", &fixture, "fixture input")
                .with_script(vec![ScriptedTurn {
                    ask: Some(ScriptedAsk {
                        text: "fixture question".to_owned(),
                        detail: None,
                        actions: None,
                    }),
                    ..Default::default()
                }]);
            store.create(record).await.unwrap();
        }
        sqlx::query(
            "UPDATE public.rakazo_runs SET space_id = $3, user_id = $3,
                    trigger = CASE WHEN NOT $4 THEN 'api' END,
                    task_id = CASE WHEN NOT $4 OR run_id = $2 THEN $1 END,
                    created_at = now() + CASE WHEN run_id = $2 THEN interval '1 second'
                                              ELSE interval '0 seconds' END
             WHERE run_id IN ($1, $2)",
        )
        .bind(&first)
        .bind(&second)
        .bind(&fixture)
        .bind(case == 0)
        .execute(&pool)
        .await
        .unwrap();
        let enqueue = |run_id: &str| Job {
            name: fixture.clone(),
            payload: serde_json::json!({"runId": run_id}),
            queue_name: None,
            available_at: None,
            max_attempts: Some(if run_id == first { 2 } else { 1 }),
            replace_key: Some(format!("run:{run_id}")),
        };
        queue.enqueue(&enqueue(&first)).await.unwrap();
        let running = queue
            .claim_supported(&first_worker, &supported)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(running.payload["runId"].as_str(), Some(first.as_str()));
        queue.enqueue(&enqueue(&second)).await.unwrap();
        let make_due = |run_id: &str| {
            let key = format!("run:{run_id}");
            let pool = &pool;
            async move {
                sqlx::query("UPDATE public.rakazo_jobs SET run_at = now() WHERE key = $1")
                    .bind(key)
                    .execute(pool)
                    .await
                    .unwrap();
            }
        };
        let claim_later = || async {
            let job = queue
                .claim_supported(&context.worker_id, &supported)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(job.payload["runId"].as_str(), Some(second.as_str()));
            assert_eq!(job.attempts, 1);
            job
        };
        // The first job has a claim even before its run leaves queued.
        let outcome = handler(context.clone(), claim_later().await).await.unwrap();
        assert_eq!(outcome, HandlerOutcome::Deferred);
        assert_eq!(
            store.status(&second).await.unwrap(),
            Some(RunStatus::Queued)
        );

        store.transition(&first, RunStatus::Leased).await.unwrap();
        store.transition(&first, RunStatus::Running).await.unwrap();
        assert!(queue.nack(&running, RETRY_DELAY).await.unwrap());
        make_due(&second).await;
        let outcome = handler(context.clone(), claim_later().await).await.unwrap();
        assert_eq!(outcome, HandlerOutcome::Deferred);
        assert_eq!(
            store.status(&second).await.unwrap(),
            Some(RunStatus::Queued)
        );

        make_due(&first).await;
        let retried = queue
            .claim_supported(&first_worker, &supported)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retried.payload["runId"].as_str(), Some(first.as_str()));
        assert_eq!(retried.attempts, 2);
        store.transition(&first, settled).await.unwrap();
        assert!(queue.ack(&retried).await.unwrap());
        make_due(&second).await;
        let job = claim_later().await;
        assert_eq!(
            handler(context.clone(), job.clone()).await.unwrap(),
            HandlerOutcome::Ack
        );
        assert_eq!(
            store.status(&second).await.unwrap(),
            Some(RunStatus::WaitingInput)
        );
        assert!(queue.ack(&job).await.unwrap());
    }
}
