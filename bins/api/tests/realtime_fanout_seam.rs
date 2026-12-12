//! C3 (docs/qa-comparison.md): realtime fanout seam.
//!
//! TS `PostgresRealtimeFanout` (packages/adapters/src/notifications/
//! realtime.ts) has no Rust module yet; the binary fans thread events
//! out through `threads_stream::InMemoryEventSource` instead. This
//! drives that real in-process fanout: publish-before-subscribe
//! replay by cursor, live delivery to subscribers, and per-thread
//! isolation. The Postgres LISTEN/NOTIFY leg is gated in
//! `crates/db/tests/realtime_postgres.rs` (TEST_DATABASE_URL).

use std::time::Duration;

use rakazo_api::threads_stream::InMemoryEventSource;
use rakazo_contracts::threads_events::{ProductEvent, ProductEventType};

fn event(seq: i64, thread_id: &str) -> ProductEvent {
    ProductEvent {
        id: format!("evt_{seq}"),
        space_id: "space_1".to_owned(),
        thread_id: thread_id.to_owned(),
        bot_id: "bot_1".to_owned(),
        seq,
        type_: ProductEventType::ThreadMessageCreated,
        run_id: None,
        created_at: "2026-01-01T00:00:00.000Z".to_owned(),
        payload: serde_json::json!({}),
    }
}

#[tokio::test]
async fn publish_before_subscribe_replays_after_cursor_in_seq_order() {
    let source = InMemoryEventSource::new();
    // Stored out of order; replay re-sorts by seq (TS `eventsAfter`).
    for seq in [3, 1, 2] {
        source.publish(event(seq, "thread_1")).await;
    }
    let (replay, _live) = source.subscribe("thread_1", 1).await;
    assert_eq!(replay.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);
    let (all, _live) = source.subscribe("thread_1", -1).await;
    assert_eq!(all.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
    // A different thread has nothing stored.
    let (none, _live) = source.subscribe("thread_2", -1).await;
    assert!(none.is_empty());
}

#[tokio::test]
async fn live_publish_reaches_subscriber_and_stays_on_its_thread() {
    let source = InMemoryEventSource::new();
    let (_replay, mut live) = source.subscribe("thread_1", -1).await;
    source.publish(event(5, "thread_1")).await;
    let received = tokio::time::timeout(Duration::from_secs(2), live.recv())
        .await
        .expect("live delivery within deadline")
        .expect("broadcast receiver open");
    assert_eq!(received.seq, 5);
    assert_eq!(received.thread_id, "thread_1");

    // Publishing on another thread does not wake this subscriber.
    source.publish(event(6, "thread_2")).await;
    let outcome = tokio::time::timeout(Duration::from_millis(100), live.recv()).await;
    assert!(outcome.is_err(), "expected no delivery, got {outcome:?}");
    assert_eq!(
        source.events_after("thread_2", -1).await.len(),
        1,
        "thread_2 event is stored under its own thread"
    );
}
