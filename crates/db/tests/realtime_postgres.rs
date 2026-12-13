//! C3 (docs/qa-comparison.md): Postgres realtime leg, gated like the
//! other `*_postgres.rs` suites — runs only when TEST_DATABASE_URL is
//! set (point it at a disposable Postgres); when unset it passes as
//! skipped.
//!
//! TS source: packages/adapters/src/notifications/realtime.ts
//! (`PostgresRealtimeFanout`: LISTEN on channel `rakazo_events`,
//! publish via `SELECT pg_notify($1, $2)` with a `{topic, payload}`
//! JSON envelope). There is no Rust fanout module yet, so this drives
//! the pieces that exist: `DatabaseUrls::realtime_pool` (pool.rs,
//! `REALTIME_DATABASE_URL` else `DATABASE_URL`, application_name
//! `rakazo-realtime`) plus sqlx `PgListener` on that pool, and a
//! publisher pool issuing the same `pg_notify` the TS fanout issues.

use std::time::Duration;

use rakazo_db::pool::DatabaseUrls;
use sqlx::Executor;
use sqlx::postgres::{PgListener, PgPoolOptions};

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn realtime_pool_listen_receives_pg_notify_envelope() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let urls = DatabaseUrls {
        app_url: url.clone(),
        migration_url: url.clone(),
        realtime_url: url.clone(),
        separate: false,
    };
    let realtime_pool = urls.realtime_pool().await.expect("realtime pool connects");
    let mut listener = PgListener::connect_with(&realtime_pool)
        .await
        .expect("listener acquires a realtime connection");
    listener
        .listen("rakazo_events")
        .await
        .expect("LISTEN rakazo_events");

    let publisher = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("publisher pool connects");
    let envelope = serde_json::json!({ "topic": "thread:thread-1", "payload": "wake" }).to_string();
    publisher
        .execute(
            sqlx::query("SELECT pg_notify($1, $2)")
                .bind("rakazo_events")
                .bind(&envelope),
        )
        .await
        .expect("pg_notify publish");

    let notification = tokio::time::timeout(Duration::from_secs(5), listener.recv())
        .await
        .expect("notification within deadline")
        .expect("listener recv");
    assert_eq!(notification.channel(), "rakazo_events");
    assert_eq!(notification.payload(), envelope);
    let parsed: serde_json::Value =
        serde_json::from_str(notification.payload()).expect("envelope is JSON");
    assert_eq!(parsed["topic"], "thread:thread-1");
    assert_eq!(parsed["payload"], "wake");

    // Postgres refuses NOTIFY payloads over its own limit (the TS
    // fanout pre-checks its envelope against 7,900 bytes); the server
    // limit is the floor any Rust fanout inherits.
    let oversized = "x".repeat(9_000);
    let refused = publisher
        .execute(
            sqlx::query("SELECT pg_notify($1, $2)")
                .bind("rakazo_events")
                .bind(&oversized),
        )
        .await;
    assert!(refused.is_err(), "oversized NOTIFY payload must be refused");
}
