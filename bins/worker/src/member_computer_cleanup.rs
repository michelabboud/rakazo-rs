//! Retired member computer cleanup (ORG-22 D10/D11):
//! the backup job behind a retirement deletes the
//! computer with its machine and saved home. TS source:
//! `packages/adapters/src/computers/member-computers.ts`
//! (`deleteRetiredMemberComputer`), job
//! `computer.member-cleanup` from
//! `packages/db/src/computers/computers.ts`.
//!
//! A row that is not retired under this computer's own
//! key is left alone and the job ends well. The row
//! goes last: a machine or home that fails to delete
//! keeps it for the next try (the job is nacked).

use std::path::PathBuf;
use std::sync::Arc;

use sqlx::{PgPool, Row};

use rakazo_adapters::computer_providers;
use rakazo_adapters::computers::{ComputerRef, SandboxError, SandboxProvider};
use rakazo_adapters::types::AdapterContext;

use crate::dispatch::{HandlerOutcome, JobHandler};

/// The job's task name (TS `memberComputerCleanupJob`).
pub const MEMBER_COMPUTER_CLEANUP_TASK: &str = "computer.member-cleanup";

fn err_string(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn data_dir() -> PathBuf {
    std::env::var_os("DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("./data"))
}

/// Remove one home tree (the worker twin of the api's
/// `remove_agent_home`): one path segment under
/// `<data_dir>/homes`; a missing home is already gone.
fn remove_home(home_key: &str) -> Result<(), String> {
    if home_key.is_empty()
        || home_key == "."
        || home_key == ".."
        || home_key.contains('/')
        || home_key.contains('\\')
    {
        return Err(format!("invalid home key {home_key:?}"));
    }
    let target = data_dir().join("homes").join(home_key);
    let metadata = match std::fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let removed = if metadata.file_type().is_symlink() || !metadata.is_dir() {
        std::fs::remove_file(&target)
    } else {
        std::fs::remove_dir_all(&target)
    };
    removed.map_err(err_string)
}

async fn destroy_machine(
    space_id: &str,
    user_id: &str,
    computer_id: &str,
    kind_text: &str,
    provider_ref: &str,
) -> Result<(), String> {
    let options = computer_providers::SandboxProviderOptions {
        supervisor_url: std::env::var("SANDBOX_SUPERVISOR_URL").ok(),
        supervisor_token: std::env::var("SANDBOX_SUPERVISOR_TOKEN").ok(),
        ..Default::default()
    };
    let provider = computer_providers::create("docker", &options).map_err(err_string)?;
    let computer_ref = ComputerRef {
        id: provider_ref.to_owned(),
        bot_id: String::new(),
        kind: kind_text.to_owned(),
        provider_ref: provider_ref.to_owned(),
        fresh: None,
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    };
    let _ = computer_id;
    let context = AdapterContext::new(
        "computer-member-cleanup".to_owned(),
        space_id.to_owned(),
        user_id.to_owned(),
    );
    match provider.destroy(&computer_ref, &context, false).await {
        Ok(()) => Ok(()),
        // Already gone counts as done (TS isSandboxGoneError).
        Err(SandboxError::ComputerNotFound) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// The `computer.member-cleanup` handler (D11): payload
/// `{spaceId, userId, computerId}`; deletes the retired
/// computer {D10} or acks when there is nothing retired
/// under that key.
pub fn member_computer_cleanup_handler(pool: PgPool) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let pool = pool.clone();
        Box::pin(async move {
            let computer_id = job
                .payload
                .get("computerId")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if computer_id.is_empty() {
                return Ok(HandlerOutcome::Ack);
            }
            let row = sqlx::query(
                r#"SELECT id, "spaceId", "userId", kind, "providerRef", "homeKey"
                   FROM computers
                   WHERE id = $1 AND scope = 'member' AND "scopeKey" = $2"#,
            )
            .bind(&computer_id)
            .bind(format!("retired:{computer_id}"))
            .fetch_optional(&pool)
            .await
            .map_err(err_string)?;
            let Some(row) = row else {
                return Ok(HandlerOutcome::Ack);
            };
            let space_id: String = row.try_get("spaceId").map_err(err_string)?;
            let user_id: String = row.try_get("userId").map_err(err_string)?;
            let kind: String = row.try_get("kind").map_err(err_string)?;
            let provider_ref: Option<String> =
                row.try_get("providerRef").map_err(err_string)?;
            let home_key: String = row.try_get("homeKey").map_err(err_string)?;

            sqlx::query(
                r#"UPDATE computer_runs
                    SET "endedAt" = CURRENT_TIMESTAMP, "endReason" = 'deleted'
                    WHERE "computerId" = $1 AND "endedAt" IS NULL"#,
            )
            .bind(&computer_id)
            .execute(&pool)
            .await
            .map_err(err_string)?;
            if let Some(provider_ref) = &provider_ref {
                destroy_machine(&space_id, &user_id, &computer_id, &kind, provider_ref)
                    .await?;
            }
            remove_home(&home_key)?;
            sqlx::query(r#"DELETE FROM computers WHERE id = $1"#)
                .bind(&computer_id)
                .execute(&pool)
                .await
                .map_err(err_string)?;
            Ok(HandlerOutcome::Ack)
        })
    })
}
