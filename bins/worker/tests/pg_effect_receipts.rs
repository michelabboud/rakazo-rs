//! H5-rest step 2 gated PG proof: effect receipts survive a fresh
//! repository instance (the reclaim shape — a reclaimed attempt replays
//! the recorded effect instead of re-running it), first writer wins, and
//! the approval-pause checkpoint round-trips through `rakazo_runs` under
//! its fence (a stale fence writes nothing).

use rakazo_db::EffectReceiptRepository;
use rakazo_worker::run_store::{PgRunStore, RunRecord};
use rakazo_contracts::ids::RunStatus;
use serde_json::json;
use sqlx::postgres::PgPoolOptions;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_effect_receipts_and_pause_checkpoint_survive_reclaim() {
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
    rakazo_worker::run_store::ensure_run_schema(&pool)
        .await
        .expect("rakazo_runs schema");

    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let run_id = format!("run_receipts_{run}");
    let effect_key = format!("{run_id}:send_email:abc123");

    // Receipts: record under one instance, read back under a fresh one.
    let repo = EffectReceiptRepository::new(pool.clone());
    repo.ensure_schema().await.expect("receipt schema");
    assert_eq!(repo.get(&run_id, &effect_key).await.unwrap(), None);
    repo.record(&run_id, &effect_key, &json!({ "sent": true }))
        .await
        .expect("record receipt");
    let reclaimed = EffectReceiptRepository::new(pool.clone());
    assert_eq!(
        reclaimed.get(&run_id, &effect_key).await.unwrap(),
        Some(json!({ "sent": true })),
        "receipt survives into the reclaiming instance"
    );
    // First writer wins: a duplicate record never overwrites.
    reclaimed
        .record(&run_id, &effect_key, &json!({ "sent": false }))
        .await
        .expect("duplicate record is a no-op");
    assert_eq!(
        repo.get(&run_id, &effect_key).await.unwrap(),
        Some(json!({ "sent": true }))
    );

    // Pause checkpoint: fenced write, stale fence refused, fresh read.
    let store = PgRunStore::new(pool.clone());
    store
        .create(RunRecord::new(&run_id, "bot-r", "thread-r", "send it"))
        .await
        .expect("seed run");
    store
        .transition(&run_id, RunStatus::Leased)
        .await
        .expect("lease run");
    store
        .transition(&run_id, RunStatus::Running)
        .await
        .expect("start run");
    let fence = store.get(&run_id).await.unwrap().unwrap().fence;
    let checkpoint = json!({
        "approvalPause": {
            "executionId": "exec-1",
            "tool": "send_email",
            "args": { "to": "a@b.c" },
            "effectKey": effect_key,
        }
    });
    assert!(
        !store
            .pause_for_approval_fenced(&run_id, fence + 99, checkpoint.clone())
            .await
            .expect("stale pause answers"),
        "stale fence writes nothing"
    );
    assert!(
        store
            .pause_for_approval_fenced(&run_id, fence, checkpoint.clone())
            .await
            .expect("pause under fence"),
        "pause under the lease fence lands"
    );
    let fresh = PgRunStore::new(pool.clone());
    let record = fresh.get(&run_id).await.unwrap().unwrap();
    assert_eq!(record.status, RunStatus::WaitingInput);
    assert_eq!(record.checkpoint, Some(checkpoint), "checkpoint round-trips");

    let _ = sqlx::query("DELETE FROM tool_effect_receipts WHERE run_id = $1")
        .bind(&run_id)
        .execute(&pool)
        .await;
    let _ = sqlx::query("DELETE FROM public.rakazo_runs WHERE run_id = $1")
        .bind(&run_id)
        .execute(&pool)
        .await;
    pool.close().await;
}
