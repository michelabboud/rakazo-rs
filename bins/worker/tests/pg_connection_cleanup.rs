#![allow(dead_code, clippy::too_many_arguments)]

//! CON-12 worker cases: payload validation (J2), busy
//! replacement under the same key at attempt 0 (J7),
//! hosted busy and undecided retries (J7/J8), missing
//! credentials deferral (J4), and the last attempt's
//! backoff (J9/J10). The engine cases live in the
//! adapters suite.

use std::sync::Arc;

use serde_json::json;
use sqlx::PgPool;

use rakazo_adapters::apps::fake::FakeConnector;
use rakazo_adapters::apps::provider::AppError;
use rakazo_adapters::apps::registry::ProviderRegistry;
use rakazo_db::connections::ConnectionDeps;
use rakazo_db::provider_gate::ProviderGate;
use rakazo_db::queue::{Job, PgJobQueue};
use rakazo_worker::connection_cleanup::{
    TASK_CLEANUP, TASK_HOSTED_SIGN_IN_CLEANUP, connection_cleanup_handler,
};
use rakazo_worker::dispatch::{HandlerOutcome, JobContext};
use rakazo_worker::queue::WorkerQueue;

#[path = "../../api/src/pg_test_schema.rs"]
mod pg_test_schema;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

fn ctx(pool: &PgPool) -> JobContext {
    JobContext {
        worker_id: "test-worker".to_owned(),
        stopping: rakazo_adapters::AbortSignal::new(),
        drain: rakazo_adapters::AbortSignal::new(),
        queue: Arc::new(WorkerQueue::pg(PgJobQueue::new(pool.clone()))),
    }
}

fn nonce() -> String {
    rakazo_auth::generate_session_token()
        .expect("nonce")
        .chars()
        .take(8)
        .collect()
}

fn deps_with_fake(pool: &PgPool, fake: &Arc<FakeConnector>) -> Arc<ConnectionDeps> {
    let connector: Arc<dyn rakazo_adapters::apps::provider::AppConnector> = fake.clone();
    let mut settings = rakazo_adapters::apps::settings::IntegrationProviderSettings::new(
        pool.clone(),
        Some("test-secret-for-pg-tests-only-0123456789".to_string()),
    );
    settings.with_fallbacks(std::collections::HashMap::from([(
        "composio".to_string(),
        connector.clone(),
    )]));
    let registry = ProviderRegistry::new(vec![connector]).with_default("composio");
    Arc::new(ConnectionDeps::with_parts(
        pool.clone(),
        ProviderGate::new(4),
        settings,
        registry,
    ))
}

async fn seed_personal(pool: &PgPool, tag: &str) -> (String, String) {
    let run = nonce();
    let (user, space) = (format!("user_{tag}_{run}"), format!("space_{tag}_{run}"));
    let org = format!("org_{tag}_{run}");
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name, "isDefault") VALUES ($1, $2, 'S', true)"#)
        .bind(&space)
        .bind(&org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "emailVerified", "createdAt", "updatedAt") VALUES ($1, $2, $1, true, now(), now())"#)
        .bind(&user)
        .bind(format!("{user}@example.test"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#)
        .bind(format!("m_{user}"))
        .bind(&org)
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
    (user, space)
}

async fn enqueue_cleanup(pool: &PgPool, payload: serde_json::Value) -> String {
    let queue = PgJobQueue::new(pool.clone());
    let key = format!(
        "connection.cleanup:{}",
        json!([payload["spaceId"], payload["userId"], payload["connectorId"], payload["provider"], payload.get("ref").cloned().unwrap_or(serde_json::Value::Null)])
    );
    queue
        .enqueue(&Job {
            name: TASK_CLEANUP.to_string(),
            payload,
            queue_name: None,
            available_at: None,
            max_attempts: Some(125),
            replace_key: Some(key.clone()),
        })
        .await
        .unwrap();
    key
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_connection_cleanup_handler_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let (user, space) = seed_personal(&pool, "jobs").await;
        let fake = Arc::new(FakeConnector::new("composio"));
        let deps = deps_with_fake(&pool, &fake);
        let handler = connection_cleanup_handler(deps.clone());
        let queue = PgJobQueue::new(pool.clone());

        // J2: an invalid payload finishes permanently.
        let bad_key = enqueue_cleanup(
            &pool,
            json!({"spaceId": space, "connectorId": "composio"}),
        )
        .await;
        let job = queue
            .claim_supported("w1", None, &[TASK_CLEANUP.to_string()])
            .await
            .unwrap()
            .expect("job claimed");
        let outcome = handler(ctx(&pool), job).await.unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack);
        let gone: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs WHERE key = $1 AND locked_by IS NOT NULL")
            .bind(&bad_key)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(gone, 1, "handler acked without nacking (the dispatch loop owns the ack)");

        // J7: busy scope replaces the job under its key
        // at attempt 0, due in 15 seconds.
        let payload = json!({
            "spaceId": space, "userId": user, "connectorId": "composio",
            "provider": "gmail", "ref": "acct-busy"
        });
        let key = enqueue_cleanup(&pool, payload.clone()).await;
        let mut holder = pool.begin().await.unwrap();
        let owner = rakazo_adapters::apps::scope::ConnectionOwner::personal(&space, &user);
        rakazo_adapters::apps::scope::lock_scope(&mut holder, &owner, "composio", "gmail")
            .await
            .unwrap();
        let job = queue
            .claim_supported("w1", None, &[TASK_CLEANUP.to_string()])
            .await
            .unwrap()
            .expect("job claimed");
        assert_eq!(job.replace_key.as_deref(), Some(key.as_str()));
        let outcome = handler(ctx(&pool), job).await.unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack);
        holder.rollback().await.unwrap();
        let (attempts, run_at): (i32, chrono::DateTime<chrono::Utc>) =
            sqlx::query_as("SELECT attempts, run_at FROM rakazo_jobs WHERE key = $1")
                .bind(&key)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempts, 0, "replacement starts afresh");
        let in_15s = chrono::Utc::now() + chrono::Duration::seconds(10);
        assert!(run_at > in_15s, "run_at {run_at} should be ~15s out");

        // J8: an undecided cleanup retries in 10 minutes.
        sqlx::query(
            r#"INSERT INTO connections (id, "spaceId", "userId", "connectorId", provider,
               "displayName", status, "providerRef", metadata, "createdAt", "updatedAt")
               VALUES ('pend1', $1, $2, 'composio', 'gmail', 'pend1', 'pending', NULL, '{}', now(), now())"#,
        )
        .bind(&space)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        let mut fake_undecided = (*fake).clone();
        fake_undecided.traits.revoke_unreferenced = true;
        let deps_undecided = deps_with_fake(&pool, &Arc::new(fake_undecided));
        let handler_undecided = connection_cleanup_handler(deps_undecided);
        let undecided_payload = json!({
            "spaceId": space, "userId": user, "connectorId": "composio", "provider": "gmail"
        });
        enqueue_cleanup(&pool, undecided_payload).await;
        let job = queue
            .claim_supported("w1", None, &[TASK_CLEANUP.to_string()])
            .await
            .unwrap()
            .expect("job claimed");
        let outcome = handler_undecided(ctx(&pool), job).await.unwrap();
        assert!(
            matches!(outcome, HandlerOutcome::Retry { delay_secs } if delay_secs >= 600),
            "{outcome:?}"
        );

        // J4: no credentials for the connector defers.
        let bare_deps = Arc::new(ConnectionDeps::new(
            pool.clone(),
            Some("test-secret-for-pg-tests-only-0123456789".to_string()),
        ));
        let handler_bare = connection_cleanup_handler(bare_deps);
        enqueue_cleanup(
            &pool,
            json!({"spaceId": space, "userId": user, "connectorId": "composio", "provider": "gmail", "ref": "acct-x"}),
        )
        .await;
        let job = queue
            .claim_supported("w1", None, &[TASK_CLEANUP.to_string()])
            .await
            .unwrap()
            .expect("job claimed");
        let outcome = handler_bare(ctx(&pool), job).await.unwrap();
        assert!(
            matches!(outcome, HandlerOutcome::Retry { delay_secs } if delay_secs >= 600),
            "no-credentials defers 10 minutes: {outcome:?}"
        );

        // J9/J10: a failing provider on the last attempt
        // retries with the capped backoff.
        let mut failing = (*fake).clone();
        failing.revoke_error = Some(AppError::Refused("provider refused".to_string()));
        let deps_failing = deps_with_fake(&pool, &Arc::new(failing));
        let handler_failing = connection_cleanup_handler(deps_failing);
        enqueue_cleanup(
            &pool,
            json!({"spaceId": space, "userId": user, "connectorId": "composio", "provider": "gmail", "ref": "acct-fail"}),
        )
        .await;
        let mut job = queue
            .claim_supported("w1", None, &[TASK_CLEANUP.to_string()])
            .await
            .unwrap()
            .expect("job claimed");
        job.attempts = 124;
        job.max_attempts = 125;
        let outcome = handler_failing(ctx(&pool), job).await.unwrap();
        assert!(
            matches!(outcome, HandlerOutcome::Retry { delay_secs } if delay_secs > 20_000),
            "capped backoff: {outcome:?}"
        );

        // Hosted busy: a plain retry after the slot wait.
        let hosted = json!({
            "organizationId": "org-x", "spaceId": space, "userId": user,
            "connectorId": "composio", "provider": "gmail", "connectionId": "hbusy"
        });
        queue
            .enqueue(&Job {
                name: TASK_HOSTED_SIGN_IN_CLEANUP.to_string(),
                payload: hosted,
                queue_name: None,
                available_at: None,
                max_attempts: Some(125),
                replace_key: Some("connection.hosted-sign-in-cleanup:hbusy".to_string()),
            })
            .await
            .unwrap();
        let mut holder = pool.begin().await.unwrap();
        let shared = rakazo_adapters::apps::scope::ConnectionOwner::shared(&space, &user, "org-x");
        rakazo_adapters::apps::scope::lock_scope(&mut holder, &shared, "composio", "gmail")
            .await
            .unwrap();
        let job = queue
            .claim_supported("w1", None, &[TASK_HOSTED_SIGN_IN_CLEANUP.to_string()])
            .await
            .unwrap()
            .expect("hosted job claimed");
        let outcome = handler(ctx(&pool), job).await.unwrap();
        holder.rollback().await.unwrap();
        assert!(
            matches!(outcome, HandlerOutcome::Retry { delay_secs } if delay_secs >= 2),
            "hosted busy retries after the slot wait: {outcome:?}"
        );
    })
    .await;
}
