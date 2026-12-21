//! MSG-24 acceptance (listener half): one shared connection,
//! catch-up after a kill, malformed envelopes ignored, the
//! NOTIFY size cap, and drop-unsubscribe (Z1–Z5, Z14).

use std::sync::Arc;
use std::time::Duration;

use rakazo_db::realtime::{MAX_NOTIFY_PAYLOAD_BYTES, Realtime, publish};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// Run one test body against a fresh throwaway database,
/// dropping it afterwards even on panic. No schema is needed:
/// NOTIFY and pg_stat_activity are catalog-level.
async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'realtime_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_lazy_with(options.database(&dbname).options([("TimeZone", "UTC")]));
    let check = tokio::spawn({
        let pool = pool.clone();
        async move { exercise(pool).await }
    })
    .await;
    pool.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    check.unwrap();
}

fn listener_pool(pool: &PgPool) -> PgPool {
    // A dedicated pool (the throwaway database's own options)
    // whose connections carry the test application name, so
    // pg_stat_activity can count them.
    let options = (*pool.connect_options())
        .clone()
        .application_name("rakazo-realtime-listener");
    PgPoolOptions::new()
        .max_connections(2)
        .connect_lazy_with(options)
}

async fn listener_backends(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity WHERE application_name LIKE 'rakazo-realtime-listener-%'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn recv_payload(
    sub: &mut rakazo_db::realtime::Subscription,
    _what: &str,
) -> (String, String) {
    let (topic, payload) = tokio::time::timeout(Duration::from_secs(10), sub.recv())
        .await
        .expect("payload within timeout")
        .expect("subscription open");
    (topic.to_string(), payload.to_string())
}

async fn next_nonempty(
    sub: &mut rakazo_db::realtime::Subscription,
    what: &str,
) -> (String, String) {
    loop {
        let (topic, payload) = recv_payload(sub, what).await;
        if !payload.is_empty() {
            return (topic, payload);
        }
    }
}

/// Acceptance 1 (Z1, Z2): two topics and a prefix over one
/// connection; publishers reach the right subscribers.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn one_connection_serves_many_topics() {
    with_database(|pool| async move {
        let realtime = Arc::new(Realtime::new(listener_pool(&pool)));
        let mut alpha = realtime.subscribe("alpha-topic");
        let mut beta = realtime.subscribe("beta-topic");
        let mut prefixed = realtime.subscribe_prefix("alpha-");
        // Subscribing answers at once; the connection opens
        // behind it, exactly one backend.
        for _ in 0..50 {
            if listener_backends(&pool).await == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(listener_backends(&pool).await, 1, "one LISTEN connection");

        publish(&pool, "alpha-topic", "for-alpha").await.unwrap();
        let (topic, payload) = next_nonempty(&mut alpha, "alpha payload").await;
        assert_eq!(
            (topic.as_str(), payload.as_str()),
            ("alpha-topic", "for-alpha")
        );
        let (topic, payload) = next_nonempty(&mut prefixed, "prefix payload").await;
        assert_eq!(
            (topic.as_str(), payload.as_str()),
            ("alpha-topic", "for-alpha")
        );

        publish(&pool, "beta-topic", "for-beta").await.unwrap();
        let (topic, payload) = next_nonempty(&mut beta, "beta payload").await;
        assert_eq!(
            (topic.as_str(), payload.as_str()),
            ("beta-topic", "for-beta")
        );
        // The alpha subscriber hears nothing of beta's topic.
        let extra = tokio::time::timeout(Duration::from_millis(300), alpha.recv()).await;
        assert!(extra.is_err(), "exact-topic subscriber stays in its lane");
        assert_eq!(listener_backends(&pool).await, 1, "still one connection");
    })
    .await;
}

/// Acceptance 2 (Z3, Z4): killing the listener reconnects
/// (backed off), and every subscriber gets an empty catch-up
/// before new signals flow.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn killed_listener_reconnects_with_catch_up() {
    with_database(|pool| async move {
        let realtime = Arc::new(Realtime::new(listener_pool(&pool)));
        let mut alpha = realtime.subscribe("alpha-topic");
        let mut prefixed = realtime.subscribe_prefix("alpha-");
        for _ in 0..50 {
            if listener_backends(&pool).await == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(listener_backends(&pool).await, 1);
        // Drain the connect catch-up so only the post-kill
        // catch-up can satisfy the reads below, and the
        // post-kill publish cannot race the reconnect.
        for sub in [&mut alpha, &mut prefixed] {
            let (_topic, payload) = recv_payload(sub, "initial catch-up").await;
            assert!(payload.is_empty(), "connect catch-up is empty");
        }
        let pid: i32 = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity WHERE application_name LIKE 'rakazo-realtime-listener-%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let done: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
            .bind(pid)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(done, "listener backend terminated");

        // Both subscribers receive the empty catch-up payload.
        for sub in [&mut alpha, &mut prefixed] {
            let mut saw_empty = false;
            for _ in 0..20 {
                let (_topic, payload) = recv_payload(sub, "catch-up").await;
                if payload.is_empty() {
                    saw_empty = true;
                    break;
                }
            }
            assert!(saw_empty, "empty catch-up payload after reconnect");
        }
        publish(&pool, "alpha-topic", "after-kill").await.unwrap();
        let (_topic, payload) = next_nonempty(&mut alpha, "post-kill payload").await;
        assert_eq!(payload, "after-kill");
        assert_eq!(listener_backends(&pool).await, 1, "reconnected once");
    })
    .await;
}

/// Acceptance 3 (Z1): anything that is not a
/// {topic, payload} string envelope is ignored silently.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn malformed_envelopes_are_ignored() {
    with_database(|pool| async move {
        let realtime = Arc::new(Realtime::new(listener_pool(&pool)));
        let mut sub = realtime.subscribe("alpha-topic");
        // Warm-up: the connect catch-up is the empty payload.
        let (_topic, payload) = recv_payload(&mut sub, "warm-up").await;
        assert!(payload.is_empty(), "connect catch-up is empty");
        for garbage in [
            "not json at all",
            "{}",
            "{\"topic\": \"alpha-topic\"}",
            "{\"payload\": \"x\"}",
            "{\"topic\": 7, \"payload\": \"x\"}",
            "{\"topic\": \"alpha-topic\", \"payload\": 7}",
            "[\"alpha-topic\", \"x\"]",
        ] {
            sqlx::query("SELECT pg_notify('rakazo_events', $1)")
                .bind(garbage)
                .execute(&pool)
                .await
                .unwrap();
        }
        let extra = tokio::time::timeout(Duration::from_millis(400), sub.recv()).await;
        assert!(extra.is_err(), "garbage delivered nothing");
        publish(&pool, "alpha-topic", "clean").await.unwrap();
        let (_topic, payload) = next_nonempty(&mut sub, "clean payload").await;
        assert_eq!(payload, "clean");
    })
    .await;
}

/// Acceptance 4 (Z5): the 7,900-byte envelope cap.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn publish_enforces_notify_cap() {
    with_database(|pool| async move {
        let overhead = serde_json::json!({ "topic": "t", "payload": "" })
            .to_string()
            .len();
        let fitting = "x".repeat(MAX_NOTIFY_PAYLOAD_BYTES - overhead);
        publish(&pool, "t", &fitting).await.unwrap();
        let over = "x".repeat(MAX_NOTIFY_PAYLOAD_BYTES - overhead + 1);
        let error = publish(&pool, "t", &over).await.expect_err("oversized");
        assert_eq!(
            error.to_string(),
            "Realtime signal exceeds the PostgreSQL NOTIFY payload limit"
        );
    })
    .await;
}

/// Acceptance 5 (Z14): a dropped subscription leaves no
/// topic behind and hears nothing more.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn dropped_subscription_unsubscribes() {
    with_database(|pool| async move {
        let realtime = Arc::new(Realtime::new(listener_pool(&pool)));
        let mut kept = realtime.subscribe("kept-topic");
        {
            let dropped = realtime.subscribe("gone-topic");
            assert_eq!(realtime.subscriber_count(), 2);
            drop(dropped);
        }
        // Removal is best-effort synchronous; poll briefly.
        for _ in 0..20 {
            if realtime.subscriber_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(realtime.subscriber_count(), 1);
        publish(&pool, "gone-topic", "nobody hears").await.unwrap();
        publish(&pool, "kept-topic", "still here").await.unwrap();
        let (_topic, payload) = next_nonempty(&mut kept, "kept payload").await;
        assert_eq!(payload, "still here");
    })
    .await;
}
