//! Dropping a stored secret once nothing refers to it
//! (S7-S13, S16): the backup job recorded when a
//! reference is dropped, the direct attempt after the
//! commit, and the shared-reference model/voice secret
//! row deletion. Logs carry the kind only, never the
//! reference.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};

use sha2::{Digest, Sha256};

use crate::error::DbError;
use crate::queue::{Job, PgJobQueue};

use super::holders::{ATTEMPT_MS, BACKUP_MS, Cleanup, CleanupKind, is_held};
use super::store::{SecretError, SecretStore};

const SECRET_CLEANUP_TASK: &str = "secret.cleanup";

/// The job key carries a digest, never the reference (S8).
pub fn job_key(reference: &str) -> String {
    let digest: [u8; 32] = Sha256::digest(reference.as_bytes()).into();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{SECRET_CLEANUP_TASK}:{hex}")
}

pub fn cleanup_job(cleanup: &Cleanup, available_at: Option<DateTime<Utc>>) -> Job {
    Job {
        name: SECRET_CLEANUP_TASK.to_string(),
        payload: json!({
            "kind": cleanup.kind.as_str(),
            "recordId": cleanup.record_id,
            "ref": cleanup.reference,
        }),
        queue_name: None,
        available_at,
        max_attempts: Some(20),
        replace_key: Some(job_key(&cleanup.reference)),
    }
}

fn backup_job(cleanup: &Cleanup) -> Job {
    cleanup_job(
        cleanup,
        Some(Utc::now() + chrono::Duration::milliseconds(BACKUP_MS)),
    )
}

/// S7: in the transaction that stops referring to a
/// secret, record its backup — remote references only.
pub async fn record_in(
    tx: &mut Transaction<'_, Postgres>,
    store: &SecretStore,
    cleanup: &Cleanup,
) -> Result<(), DbError> {
    if store.is_remote(&cleanup.reference) {
        PgJobQueue::enqueue_in(tx, &backup_job(cleanup)).await?;
    }
    Ok(())
}

/// S14's save side: in the transaction that saves the row
/// holding a new entry, its write-ahead job goes with
/// that commit.
pub async fn saved_in(
    tx: &mut Transaction<'_, Postgres>,
    store: &SecretStore,
    reference: &str,
) -> Result<(), DbError> {
    if store.is_remote(reference) {
        PgJobQueue::cancel_in(tx, &job_key(reference)).await?;
    }
    Ok(())
}

async fn delete_unreferenced_secret(
    pool: &PgPool,
    store: &SecretStore,
    cleanup: &Cleanup,
) -> Result<bool, SecretError> {
    // Returns true when a record holds the reference.
    if is_held(pool, cleanup).await.map_err(|_| SecretError::Unavailable)? {
        return Ok(true);
    }
    let deleted = tokio::time::timeout(
        Duration::from_millis(ATTEMPT_MS.max(0) as u64),
        store.delete(&cleanup.reference, &cleanup.record_id),
    )
    .await;
    match deleted {
        Ok(Ok(())) => Ok(false),
        Ok(Err(SecretError::NotFound)) => {
            // The entry lives under another record; retrying
            // only repeats the refusal (S12).
            tracing::warn!(
                kind = %cleanup.kind.as_str(),
                "secret cleanup cannot reach the entry under this record"
            );
            Ok(false)
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Err(SecretError::Unavailable),
    }
}

/// S9: after the saving transaction commits, delete the
/// entry now; success cancels the backup, a failure is
/// logged and handed to it. Never fails.
pub async fn finish(pool: &PgPool, store: &SecretStore, cleanup: &Cleanup) {
    if !store.is_remote(&cleanup.reference) {
        // Nothing is left behind in the store.
        let _ = store.delete(&cleanup.reference, &cleanup.record_id).await;
        return;
    }
    match delete_unreferenced_secret(pool, store, cleanup).await {
        Ok(held) => {
            // A shared reference's backup may be another
            // transaction's; it re-reads when it runs.
            if held && cleanup.kind == CleanupKind::SecretTables {
                return;
            }
            if let Some(queue) = store.queue() {
                let _ = queue.cancel(&job_key(&cleanup.reference)).await;
            }
        }
        Err(_) => {
            tracing::error!(
                kind = %cleanup.kind.as_str(),
                "secret cleanup failed; retrying"
            );
            if let Some(queue) = store.queue() {
                let _ = queue.enqueue(&cleanup_job(cleanup, None)).await;
            }
        }
    }
}

/// S15: a value written but never saved — record the
/// backup (remote only), then try the delete at once.
pub async fn clean_up_unsaved(pool: &PgPool, store: &SecretStore, cleanup: &Cleanup) {
    if store.is_remote(&cleanup.reference)
        && let Some(queue) = store.queue()
        && let Err(error) = queue.enqueue(&backup_job(cleanup)).await
    {
        tracing::error!(
            kind = %cleanup.kind.as_str(),
            "secret cleanup could not record its backup: {error}"
        );
    }
    finish(pool, store, cleanup).await;
}

/// S13's attempt behind the job: a failure surfaces so
/// the queue retries it.
pub async fn attempt(
    pool: &PgPool,
    store: &SecretStore,
    cleanup: &Cleanup,
) -> Result<(), SecretError> {
    delete_unreferenced_secret(pool, store, cleanup).await?;
    Ok(())
}

/// S16: delete a model/voice connection's shared secret
/// row only when no other credential row holds its id.
pub async fn delete_unreferenced_credential_secret(
    tx: &mut Transaction<'_, Postgres>,
    credential_kind: &str,
    credential_id: &str,
    secret_id: &str,
) -> Result<(), DbError> {
    let model_refs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_model_credentials \
         WHERE \"secretId\" = $1 AND NOT ($2 = 'model' AND id = $3)",
    )
    .bind(secret_id)
    .bind(credential_kind)
    .bind(credential_id)
    .fetch_one(&mut **tx)
    .await?;
    let voice_refs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_voice_credentials \
         WHERE \"secretId\" = $1 AND NOT ($2 = 'voice' AND id = $3)",
    )
    .bind(secret_id)
    .bind(credential_kind)
    .bind(credential_id)
    .fetch_one(&mut **tx)
    .await?;
    if model_refs + voice_refs == 0 {
        sqlx::query("DELETE FROM secrets WHERE id = $1")
            .bind(secret_id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}
