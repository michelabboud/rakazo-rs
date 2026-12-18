#![allow(dead_code, clippy::too_many_arguments)]

//! MOD-3 acceptance: the saved-secrets store and the
//! cleanup rules (S1-S16) over Postgres, with a counting
//! fake remote store.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use sqlx::PgPool;

use rakazo_auth::secret_seal::seal_secret;
use rakazo_db::queue::PgJobQueue;
use rakazo_db::secrets::cleanup::{
    attempt, clean_up_unsaved, delete_unreferenced_credential_secret, finish, job_key, record_in,
    saved_in,
};
use rakazo_db::secrets::holders::{Cleanup, CleanupKind, is_held};
use rakazo_db::secrets::{
    BoxFut, PutOptions, RemoteSecrets, SecretError, SecretStore, SecretText, StoredSecret,
};

#[path = "../../../bins/api/src/pg_test_schema.rs"]
mod pg_test_schema;

const KEY: &str = "test-encryption-key-for-mod3";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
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

/// A counting fake remote store (`infisical:v1:<id>`).
#[derive(Default)]
struct FakeRemote {
    entries: Mutex<HashMap<String, String>>,
    puts: AtomicUsize,
    deletes: AtomicUsize,
    fail_delete: AtomicBool,
    fail_put: AtomicBool,
    /// Jobs visible from inside a put (write-ahead proof).
    pool: Mutex<Option<PgPool>>,
    jobs_during_put: AtomicUsize,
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
            self.puts.fetch_add(1, Ordering::SeqCst);
            let pooled = self.pool.lock().expect("pool").clone();
            if let Some(pool) = pooled {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM rakazo_jobs WHERE task = 'secret.cleanup'",
                )
                .fetch_one(&pool)
                .await
                .unwrap_or(-1);
                self.jobs_during_put
                    .store(count.max(0) as usize, Ordering::SeqCst);
            }
            if self.fail_put.load(Ordering::SeqCst) {
                return Err(SecretError::Unavailable);
            }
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
            self.deletes.fetch_add(1, Ordering::SeqCst);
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

struct Fx {
    user: String,
    org: String,
    space: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        user: format!("user_{tag}_{run}"),
        org: format!("org_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
    };
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" (id, email, name, "emailVerified", "createdAt", "updatedAt")
           VALUES ($1, $2, $1, true, now(), now())"#,
    )
    .bind(&fx.user)
    .bind(format!("{}@example.test", fx.user))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'owner', now())"#,
    )
    .bind(format!("m_{}", fx.user))
    .bind(&fx.org)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault") VALUES ($1, $2, 'S', true)"#,
    )
    .bind(&fx.space)
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    fx
}

async fn jobs_named(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM rakazo_jobs WHERE task = $1")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn local_store() -> SecretStore {
    SecretStore::with_key(KEY.to_string())
}

fn remote_store(fake: Arc<FakeRemote>) -> SecretStore {
    local_store().with_remote(fake as Arc<dyn RemoteSecrets>)
}

/// Acceptance 1-2 (S1-S3): put/load across a restart, the
/// wrong record id is unreadable, a TS-sealed fixture
/// opens, and a remote reference without a remote store
/// is unavailable (not unreadable).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn store_put_load_and_errors() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let store = local_store();
        let stored = store
            .put(&pool, "membership-number-42", PutOptions::default())
            .await
            .expect("put");
        assert_eq!(stored.id.len(), 24, "12 random bytes as hex: {}", stored.id);
        assert!(stored.reference.starts_with("v2:"));

        // A fresh store over the same key (restart) opens it.
        let restarted = local_store();
        let opened = restarted
            .load(&stored.reference, &stored.id)
            .await
            .expect("load after restart");
        assert_eq!(opened.as_str(), "membership-number-42");

        let wrong = restarted.load(&stored.reference, "other-record").await;
        assert_eq!(wrong.err(), Some(SecretError::Unreadable));

        // A fixture sealed in the TS format opens.
        let fixture = seal_secret(KEY, "rec_fix", "fixture-value");
        let opened = restarted.load(&fixture, "rec_fix").await.expect("fixture");
        assert_eq!(opened.as_str(), "fixture-value");

        // Remote reference, no remote configured: unavailable.
        let missing = restarted.load("infisical:v1:whatever", "rec").await;
        assert_eq!(missing.err(), Some(SecretError::Unavailable));

        // Ephemeral under a remote store still seals locally.
        let fake = Arc::new(FakeRemote::default());
        let remote = remote_store(fake.clone());
        let stored = remote
            .put(
                &pool,
                "local-only",
                PutOptions {
                    record_id: None,
                    ephemeral: true,
                },
            )
            .await
            .expect("ephemeral put");
        assert!(stored.reference.starts_with("v2:"), "ephemeral stays local");
        assert_eq!(fake.puts.load(Ordering::SeqCst), 0);
    })
    .await;
}

/// Acceptance 3-5 (S7-S9, S12): dropping a sealed value
/// queues nothing; dropping a remote reference queues
/// its backup in the same transaction (a rollback leaves
/// neither); finish deletes once and cancels the backup;
/// a failed delete hands over to the backup due now.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn cleanup_lifecycle() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "life").await;
        let fake = Arc::new(FakeRemote::default());
        let store = remote_store(fake.clone()).with_queue(Arc::new(PgJobQueue::new(pool.clone())));
        let queue = store.queue().expect("queue set");

        // Sealed drop: no job ever.
        let sealed_ref = seal_secret(KEY, "rec_local", "x");
        let cleanup = Cleanup {
            kind: CleanupKind::SecretRow,
            record_id: "rec_local".to_string(),
            reference: sealed_ref,
        };
        let mut tx = pool.begin().await.unwrap();
        record_in(&mut tx, &store, &cleanup).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(jobs_named(&pool, "secret.cleanup").await, 0);

        // Remote drop: backup in the transaction; rollback
        // leaves neither job nor deletion.
        let stored = store
            .put(
                &pool,
                "remote-value",
                PutOptions {
                    record_id: Some("rec_remote".to_string()),
                    ephemeral: false,
                },
            )
            .await
            .expect("remote put");
        assert!(fake.has("rec_remote"));
        // The put's write-ahead job is cancelled by the
        // save below.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", kind, ciphertext) VALUES ('rec_remote', $1, 'model', $2)"#,
        )
        .bind(&fx.user)
        .bind(&stored.reference)
        .execute(&mut *tx)
        .await
        .unwrap();
        saved_in(&mut tx, &store, &stored.reference).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            jobs_named(&pool, "secret.cleanup").await,
            0,
            "write-ahead cancelled by the save"
        );

        let cleanup = Cleanup {
            kind: CleanupKind::SecretRow,
            record_id: "rec_remote".to_string(),
            reference: stored.reference.clone(),
        };
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM secrets WHERE id = 'rec_remote'")
            .execute(&mut *tx)
            .await
            .unwrap();
        record_in(&mut tx, &store, &cleanup).await.unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(
            jobs_named(&pool, "secret.cleanup").await,
            0,
            "rollback leaves no backup"
        );
        assert!(fake.has("rec_remote"), "rollback deletes nothing");

        // Committed drop + finish: one delete, no backup.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM secrets WHERE id = 'rec_remote'")
            .execute(&mut *tx)
            .await
            .unwrap();
        record_in(&mut tx, &store, &cleanup).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(jobs_named(&pool, "secret.cleanup").await, 1);
        finish(&pool, &store, &cleanup).await;
        assert!(!fake.has("rec_remote"), "entry deleted once");
        assert_eq!(fake.deletes.load(Ordering::SeqCst), 1);
        assert_eq!(jobs_named(&pool, "secret.cleanup").await, 0);

        // Failed delete: the backup is made due now under
        // the same key; clearing the failure lets the
        // attempt finish, and a second attempt does nothing.
        let stored2 = store
            .put(
                &pool,
                "second",
                PutOptions {
                    record_id: Some("rec_second".to_string()),
                    ephemeral: false,
                },
            )
            .await
            .expect("second put");
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", kind, ciphertext) VALUES ('rec_second', $1, 'model', $2)"#,
        )
        .bind(&fx.user)
        .bind(&stored2.reference)
        .execute(&mut *tx)
        .await
        .unwrap();
        saved_in(&mut tx, &store, &stored2.reference).await.unwrap();
        tx.commit().await.unwrap();
        let cleanup2 = Cleanup {
            kind: CleanupKind::SecretRow,
            record_id: "rec_second".to_string(),
            reference: stored2.reference.clone(),
        };
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM secrets WHERE id = 'rec_second'")
            .execute(&mut *tx)
            .await
            .unwrap();
        record_in(&mut tx, &store, &cleanup2).await.unwrap();
        tx.commit().await.unwrap();

        fake.fail_delete.store(true, Ordering::SeqCst);
        finish(&pool, &store, &cleanup2).await;
        assert!(fake.has("rec_second"), "failed delete keeps the entry");
        let due: Option<String> = sqlx::query_scalar(
            "SELECT run_at::text FROM rakazo_jobs WHERE key = $1",
        )
        .bind(job_key(&stored2.reference))
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert!(due.is_some(), "backup job handed over under the same key");
        let _ = queue;

        fake.fail_delete.store(false, Ordering::SeqCst);
        attempt(&pool, &store, &cleanup2).await.expect("attempt");
        assert!(!fake.has("rec_second"));
        attempt(&pool, &store, &cleanup2)
            .await
            .expect("second attempt is a no-op");
    })
    .await;
}

/// Acceptance 6-7 (S10/S11): the held check per kind —
/// the holding row counts, a changed row does not; a
/// reference two secret rows share keeps its backup job
/// and entry when one row goes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn held_checks_per_kind() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "held").await;
        let reference = "infisical:v1:shared-ref";

        // secret_row: the row itself.
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", kind, ciphertext) VALUES ('held_row', $1, 'model', $2)"#,
        )
        .bind(&fx.user)
        .bind(reference)
        .execute(&pool)
        .await
        .unwrap();
        let by_row = Cleanup {
            kind: CleanupKind::SecretRow,
            record_id: "held_row".to_string(),
            reference: reference.to_string(),
        };
        assert!(is_held(&pool, &by_row).await.unwrap(), "row holds it");
        sqlx::query("UPDATE secrets SET ciphertext = 'infisical:v1:other' WHERE id = 'held_row'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(!is_held(&pool, &by_row).await.unwrap(), "changed row frees it");

        // secret_tables: a vault row holding it counts.
        sqlx::query(
            r#"INSERT INTO vault_credentials (id, "userId", name, origin, auth, ciphertext, "updatedAt")
               VALUES ('held_vault', $1, 'held-item', '', '{"type":"api_key"}', $2, now())"#,
        )
        .bind(&fx.user)
        .bind(reference)
        .execute(&pool)
        .await
        .unwrap();
        let by_tables = Cleanup {
            kind: CleanupKind::SecretTables,
            record_id: "unused".to_string(),
            reference: reference.to_string(),
        };
        assert!(is_held(&pool, &by_tables).await.unwrap(), "vault row holds it");

        // store_write: an integration config row holds it.
        sqlx::query(
            r#"INSERT INTO integration_provider_configs (id, ciphertext, "updatedAt")
               VALUES ('composio', $1, now())"#,
        )
        .bind(reference)
        .execute(&pool)
        .await
        .unwrap();
        let by_write = Cleanup {
            kind: CleanupKind::StoreWrite,
            record_id: "unused".to_string(),
            reference: reference.to_string(),
        };
        assert!(is_held(&pool, &by_write).await.unwrap(), "config row holds it");

        // deployment_model: the singleton settings row.
        sqlx::query(
            r#"INSERT INTO deployment_settings (id, "deploymentModelCredentialCipher", "updatedAt")
               VALUES ('default', $1, now())
               ON CONFLICT (id) DO UPDATE SET "deploymentModelCredentialCipher" = EXCLUDED."deploymentModelCredentialCipher""#,
        )
        .bind(reference)
        .execute(&pool)
        .await
        .unwrap();
        let by_deployment = Cleanup {
            kind: CleanupKind::DeploymentModel,
            record_id: "unused".to_string(),
            reference: reference.to_string(),
        };
        assert!(
            is_held(&pool, &by_deployment).await.unwrap(),
            "deployment row holds it"
        );

        // Shared reference: two secret rows, one removed —
        // the backup job and the entry stay (S10).
        let fake = Arc::new(FakeRemote::default());
        fake.with_entry("shared", "shared-value");
        let store = remote_store(fake.clone()).with_queue(Arc::new(PgJobQueue::new(pool.clone())));
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", kind, ciphertext) VALUES ('shared_a', $1, 'model', $2), ('shared_b', $1, 'model', $2)"#,
        )
        .bind(&fx.user)
        .bind(fake.reference_for("shared"))
        .execute(&pool)
        .await
        .unwrap();
        let cleanup = Cleanup {
            kind: CleanupKind::SecretTables,
            record_id: "shared_a".to_string(),
            reference: fake.reference_for("shared"),
        };
        sqlx::query("DELETE FROM secrets WHERE id = 'shared_a'")
            .execute(&pool)
            .await
            .unwrap();
        finish(&pool, &store, &cleanup).await;
        assert!(fake.has("shared"), "shared entry stays");
    })
    .await;
}

/// Acceptance 8+10 (S14/S16): the write-ahead job exists
/// during the remote write and the saving transaction
/// removes it; a failed save's entry is cleaned by
/// clean_up_unsaved; a shared model secret row survives
/// until the last credential lets go.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn write_ahead_and_shared_secret_row() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ahead").await;
        let fake = Arc::new(FakeRemote::default());
        *fake.pool.lock().expect("pool") = Some(pool.clone());
        let store = remote_store(fake.clone()).with_queue(Arc::new(PgJobQueue::new(pool.clone())));

        let stored = store
            .put(
                &pool,
                "ahead-value",
                PutOptions {
                    record_id: Some("rec_ahead".to_string()),
                    ephemeral: false,
                },
            )
            .await
            .expect("put with write-ahead");
        assert_eq!(
            fake.jobs_during_put.load(Ordering::SeqCst),
            1,
            "backup existed during the remote write"
        );
        assert_eq!(jobs_named(&pool, "secret.cleanup").await, 1);

        // The saving transaction removes it.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", kind, ciphertext) VALUES ('rec_ahead', $1, 'model', $2)"#,
        )
        .bind(&fx.user)
        .bind(&stored.reference)
        .execute(&mut *tx)
        .await
        .unwrap();
        saved_in(&mut tx, &store, &stored.reference).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(jobs_named(&pool, "secret.cleanup").await, 0);

        // A save that fails: clean_up_unsaved deletes it.
        let unsaved = store
            .put(
                &pool,
                "unsaved-value",
                PutOptions {
                    record_id: Some("rec_unsaved".to_string()),
                    ephemeral: false,
                },
            )
            .await
            .expect("unsaved put");
        assert!(fake.has("rec_unsaved"));
        clean_up_unsaved(
            &pool,
            &store,
            &Cleanup {
                kind: CleanupKind::StoreWrite,
                record_id: "rec_unsaved".to_string(),
                reference: unsaved.reference.clone(),
            },
        )
        .await;
        assert!(!fake.has("rec_unsaved"), "unsaved entry cleaned up");
        assert_eq!(jobs_named(&pool, "secret.cleanup").await, 0);

        // S16: two credentials share one secret row.
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", kind, ciphertext) VALUES ('sec_shared', $1, 'model', 'v2:fixture')"#,
        )
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        for id in ["cred_a", "cred_b"] {
            sqlx::query(
                r#"INSERT INTO user_model_credentials (id, "userId", provider, label, "secretId", "updatedAt")
                   VALUES ($1, $2, 'openai', $1, 'sec_shared', now())"#,
            )
            .bind(id)
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();
        }
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM user_model_credentials WHERE id = 'cred_a'")
            .execute(&mut *tx)
            .await
            .unwrap();
        delete_unreferenced_credential_secret(&mut tx, "model", "cred_a", "sec_shared")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secrets WHERE id = 'sec_shared'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(kept, 1, "second credential still holds the row");
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM user_model_credentials WHERE id = 'cred_b'")
            .execute(&mut *tx)
            .await
            .unwrap();
        delete_unreferenced_credential_secret(&mut tx, "model", "cred_b", "sec_shared")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secrets WHERE id = 'sec_shared'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(kept, 0, "last credential lets the row go");
    })
    .await;
}

