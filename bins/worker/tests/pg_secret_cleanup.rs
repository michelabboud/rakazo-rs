#![allow(dead_code, clippy::too_many_arguments)]

//! MOD-3 worker cases: the durable `secret.cleanup`
//! handler deletes when nothing holds the reference,
//! keeps it while held, drops malformed payloads and
//! unknown kinds with an ack, and retries on failure.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use sqlx::PgPool;

use rakazo_db::secrets::{BoxFut, RemoteSecrets, SecretError, SecretStore, SecretText, StoredSecret};
use rakazo_worker::dispatch::{HandlerOutcome, JobContext};
use rakazo_worker::queue::WorkerQueue;
use rakazo_worker::secret_cleanup_pg::{TASK, secret_cleanup_handler};

#[path = "../../api/src/pg_test_schema.rs"]
mod pg_test_schema;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

#[derive(Default)]
struct FakeRemote {
    entries: Mutex<HashMap<String, String>>,
    fail_delete: AtomicBool,
}

impl FakeRemote {
    fn with_entry(&self, record_id: &str, plaintext: &str) {
        self.entries
            .lock()
            .expect("entries")
            .insert(self.reference_for(record_id), plaintext.to_string());
    }
    fn has(&self, record_id: &str) -> bool {
        self.entries
            .lock()
            .expect("entries")
            .contains_key(&self.reference_for(record_id))
    }
}

impl RemoteSecrets for FakeRemote {
    fn reference_for(&self, record_id: &str) -> String {
        format!("infisical:v1:{record_id}")
    }
    fn put<'a>(
        &'a self,
        record_id: &'a str,
        plaintext: &'a str,
    ) -> BoxFut<'a, Result<StoredSecret, SecretError>> {
        Box::pin(async move {
            let reference = self.reference_for(record_id);
            self.entries
                .lock()
                .expect("entries")
                .insert(reference.clone(), plaintext.to_string());
            Ok(StoredSecret {
                id: record_id.to_string(),
                reference,
            })
        })
    }
    fn load<'a>(
        &'a self,
        reference: &'a str,
        _record_id: &'a str,
    ) -> BoxFut<'a, Result<SecretText, SecretError>> {
        Box::pin(async move {
            self.entries
                .lock()
                .expect("entries")
                .get(reference)
                .map(|value| SecretText::new(value.clone()))
                .ok_or(SecretError::NotFound)
        })
    }
    fn delete<'a>(
        &'a self,
        reference: &'a str,
        _record_id: &'a str,
    ) -> BoxFut<'a, Result<(), SecretError>> {
        Box::pin(async move {
            if self.fail_delete.load(Ordering::SeqCst) {
                return Err(SecretError::Unavailable);
            }
            match self.entries.lock().expect("entries").remove(reference) {
                Some(_) => Ok(()),
                None => Err(SecretError::NotFound),
            }
        })
    }
    fn owns(&self, reference: &str) -> bool {
        reference.starts_with("infisical:v1:")
    }
}

fn ctx(pool: &PgPool) -> JobContext {
    JobContext {
        worker_id: "test-worker".to_owned(),
        stopping: rakazo_adapters::AbortSignal::new(),
        drain: rakazo_adapters::AbortSignal::new(),
        queue: Arc::new(WorkerQueue::pg(rakazo_db::queue::PgJobQueue::new(
            pool.clone(),
        ))),
    }
}

fn job(payload: serde_json::Value) -> rakazo_db::queue::ClaimedJob {
    rakazo_db::queue::ClaimedJob {
        id: 1,
        name: TASK.to_string(),
        payload,
        queue_name: None,
        attempts: 0,
        max_attempts: 20,
        replace_key: None,
        locked_by: "test-worker".to_string(),
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn secret_cleanup_handler_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fake = Arc::new(FakeRemote::default());
        fake.with_entry("rec_a", "value-a");
        let store = Arc::new(
            SecretStore::with_key("k".to_string())
                .with_remote(fake.clone() as Arc<dyn RemoteSecrets>),
        );
        let handler = secret_cleanup_handler(pool.clone(), store);
        let context = ctx(&pool);
        let cleanup = |record: &str| {
            job(json!({
                "kind": "secret_row",
                "recordId": record,
                "ref": format!("infisical:v1:{record}")
            }))
        };

        // Nothing holds it: deleted.
        let outcome = handler(context.clone(), cleanup("rec_a")).await.expect("runs");
        assert_eq!(outcome, HandlerOutcome::Ack);
        assert!(!fake.has("rec_a"), "entry deleted");

        // Held by a secrets row: kept.
        fake.with_entry("rec_b", "value-b");
        let run = nonce();
        let user = format!("user_sec_{run}");
        sqlx::query(
            r#"INSERT INTO "user" (id, email, name, "emailVerified", "createdAt", "updatedAt")
               VALUES ($1, $2, $1, true, now(), now())"#,
        )
        .bind(&user)
        .bind(format!("{user}@example.test"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", kind, ciphertext) VALUES ('rec_b', $1, 'model', $2)"#,
        )
        .bind(&user)
        .bind(fake.reference_for("rec_b"))
        .execute(&pool)
        .await
        .unwrap();
        let outcome = handler(context.clone(), cleanup("rec_b")).await.expect("runs");
        assert_eq!(outcome, HandlerOutcome::Ack);
        assert!(fake.has("rec_b"), "held entry kept");

        // Malformed and unknown kinds drop without a delete.
        for bad in [
            json!({ "kind": "nope", "recordId": "rec_b", "ref": fake.reference_for("rec_b") }),
            json!({ "kind": "secret_row" }),
            json!({ "recordId": "rec_b", "ref": fake.reference_for("rec_b") }),
        ] {
            let outcome = handler(context.clone(), job(bad)).await.expect("drops");
            assert_eq!(outcome, HandlerOutcome::Ack);
        }
        assert!(fake.has("rec_b"), "bad payloads delete nothing");

        // A failing delete surfaces for retry.
        sqlx::query("DELETE FROM secrets WHERE id = 'rec_b'")
            .execute(&pool)
            .await
            .unwrap();
        fake.fail_delete.store(true, Ordering::SeqCst);
        let failed = handler(context.clone(), cleanup("rec_b")).await;
        assert!(failed.is_err(), "failure surfaces: {failed:?}");
        assert!(fake.has("rec_b"));
        fake.fail_delete.store(false, Ordering::SeqCst);
        let outcome = handler(context.clone(), cleanup("rec_b")).await.expect("retry runs");
        assert_eq!(outcome, HandlerOutcome::Ack);
        assert!(!fake.has("rec_b"));
    })
    .await;
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}
