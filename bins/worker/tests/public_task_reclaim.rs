//! A reclaimed run keeps its event history and projects its current attempt.

use chrono::Utc;
use rakazo_adapters::AgentRuntimeEvent;
use rakazo_contracts::ids::RunStatus;
use rakazo_db::public_tasks::RUN_ATTEMPT_RESET_EVENT;
use rakazo_worker::run_store::{PgRunStore, RunRecord};
use sqlx::PgPool;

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
