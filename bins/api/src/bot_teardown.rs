//! A bot's teardown around its rows (ORG-22): the
//! strict or lenient sandbox destroy before the rows
//! go, the after-effects after they commit, the
//! archive's after-commit half, and retired member
//! computers' deletion. TS source:
//! `packages/adapters/src/bots/child-bots.ts`
//! (`destroyBot`, `archiveBot`'s second half) and
//! `packages/adapters/src/computers/member-computers.ts`
//! (`deleteRetiredMemberComputer(s)`).
//!
//! Seams not landed yet, logged where TS calls them:
//! messaging installation removal (MSG-2 `remove_for_bot`),
//! meeting retirements (MTG-5/8), memory purge (MEM-8 —
//! the targets ride `DestroyedBot::memories`), and
//! stored-file removal (the artifact store is not wired
//! into these mounts).

use std::path::{Path, PathBuf};

use sqlx::{PgPool, Row};

use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_db::bot_lifecycle::{
    Archived, ComputerRefRow, LifecycleBot, LifecycleError,
};
use rakazo_db::member_computers::{self, Retired};
use rakazo_db::space_changes;

use crate::rpc_computer2::{ComputerSupervisor, SupervisorCall, SupervisorError};

/// Everything the teardown reaches beyond the tables.
pub struct TeardownDeps<'a> {
    pub pool: &'a PgPool,
    pub supervisor: &'a dyn ComputerSupervisor,
    /// The deployment's data directory (TS `deps.dataDir`);
    /// homes live under `<data_dir>/homes/<homeKey>`.
    pub data_dir: Option<&'a Path>,
}

impl TeardownDeps<'_> {
    fn supervisor_call(
        &self,
        space_id: &str,
        user_id: &str,
        bot_id: &str,
        computer: &ComputerRefRow,
    ) -> SupervisorCall {
        SupervisorCall {
            bot_id: bot_id.to_owned(),
            computer_id: computer.id.clone(),
            space_id: space_id.to_owned(),
            user_id: user_id.to_owned(),
            kind: computer.kind.clone(),
            provider_ref: Some(computer.provider_ref.clone()),
            home_path: None,
            control_token: None,
            screen_lease_id: None,
        }
    }
}

/// How a destroy treats a machine that will not die
/// (D3): `bots/remove` is lenient, space deletion strict.
#[derive(Clone, Copy, Debug)]
pub struct DestroyOptions {
    pub delete_memories: bool,
    pub strict: bool,
}

/// What a destroy answered (D4).
#[derive(Clone, Debug, Default)]
pub struct DestroyOutcome {
    pub removed_group_ids: Vec<String>,
    pub already_removed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum TeardownError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Lifecycle(#[from] LifecycleError),
    #[error("{0}")]
    Sandbox(String),
}

impl From<rakazo_db::space_deletion::SpaceDeletionError> for TeardownError {
    fn from(error: rakazo_db::space_deletion::SpaceDeletionError) -> Self {
        match error {
            rakazo_db::space_deletion::SpaceDeletionError::Database(inner) => {
                TeardownError::Database(inner)
            }
            other => TeardownError::Sandbox(other.to_string()),
        }
    }
}

pub type TeardownResult<T> = Result<T, TeardownError>;

fn supervisor_message(error: &SupervisorError) -> String {
    match error {
        SupervisorError::Busy(message)
        | SupervisorError::Gone(message)
        | SupervisorError::NotFound(message)
        | SupervisorError::Unavailable(message)
        | SupervisorError::ProvisionLimit(message) => message.clone(),
    }
}

/// The deployment data directory (TS `deps.dataDir`).
pub fn data_dir() -> PathBuf {
    std::env::var_os("DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("./data"))
}

/// Remove one computer home from this host (D10, TS
/// `removeAgentHome`): the key is one path segment
/// under `<data_dir>/homes`; anything else is refused.
/// A missing home is already gone.
pub fn remove_agent_home(data_dir: &Path, home_key: &str) -> TeardownResult<()> {
    if home_key.is_empty()
        || home_key == "."
        || home_key == ".."
        || home_key.contains('/')
        || home_key.contains('\\')
    {
        return Err(TeardownError::Sandbox(format!(
            "invalid home key {home_key:?}"
        )));
    }
    let target = data_dir.join("homes").join(home_key);
    let metadata = match std::fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(TeardownError::Database(sqlx::Error::Io(error))),
    };
    let removed = if metadata.file_type().is_symlink() || !metadata.is_dir() {
        std::fs::remove_file(&target)
    } else {
        std::fs::remove_dir_all(&target)
    };
    removed.map_err(|error| TeardownError::Database(sqlx::Error::Io(error)))?;
    Ok(())
}

async fn cancel_jobs(pool: &PgPool, keys: &[String]) {
    if keys.is_empty() {
        return;
    }
    if let Err(error) = sqlx::query(r#"DELETE FROM rakazo_jobs WHERE key = ANY($1)"#)
        .bind(keys)
        .execute(pool)
        .await
    {
        tracing::warn!(error = %error, "teardown job cancel failed");
    }
}

async fn record_run_end(pool: &PgPool, computer_id: &str, reason: &str) {
    if let Err(error) = sqlx::query(
        r#"UPDATE computer_runs
            SET "endedAt" = CURRENT_TIMESTAMP, "endReason" = $2
            WHERE "computerId" = $1 AND "endedAt" IS NULL"#,
    )
    .bind(computer_id)
    .bind(reason)
    .execute(pool)
    .await
    {
        tracing::warn!(computer_id, error = %error, "run end record failed");
    }
}

/// Delete one retired member computer (D10): end its
/// running time, destroy the machine (already gone
/// counts as done), remove its home, delete the row
/// last. Any failure keeps the row for the next try.
pub async fn delete_one_retired(
    deps: &TeardownDeps<'_>,
    computer_id: &str,
) -> TeardownResult<()> {
    let row = sqlx::query(
        r#"SELECT id, "spaceId", "userId", kind, "providerRef", "homeKey"
           FROM computers
           WHERE id = $1 AND scope = 'member' AND "scopeKey" = $2"#,
    )
    .bind(computer_id)
    .bind(format!("retired:{computer_id}"))
    .fetch_optional(deps.pool)
    .await?;
    let Some(row) = row else {
        return Ok(());
    };
    let computer = ComputerRefRow {
        id: row.try_get("id")?,
        space_id: row.try_get("spaceId")?,
        user_id: row.try_get("userId")?,
        kind: row.try_get("kind")?,
        provider_ref: row
        .try_get::<Option<String>, _>("providerRef")?
        .unwrap_or_default(),
        home_key: row.try_get("homeKey")?,
    };
    record_run_end(deps.pool, computer_id, "deleted").await;
    if !computer.provider_ref.is_empty() {
        let call = deps.supervisor_call(&computer.space_id, &computer.user_id, "", &computer);
        match deps.supervisor.destroy(&call).await {
        Ok(()) => {}
        Err(SupervisorError::Gone(_)) => {}
        Err(error) => {
            // The HTTP supervisor reports a gone machine
            // as NotFound from the provider; both mean
            // the machine is done (TS isSandboxGoneError).
            if matches!(error, SupervisorError::NotFound(_)) {
                // fall through
            } else {
                return Err(TeardownError::Sandbox(supervisor_message(&error)));
            }
        }
    }
    }
    match deps.data_dir {
        Some(data_dir) => remove_agent_home(data_dir, &computer.home_key)?,
        None => {
        tracing::warn!(
            home_key = %computer.home_key,
            "member computer home removal seam (no data dir)"
        );
    }
    }
    sqlx::query(r#"DELETE FROM computers WHERE id = $1"#)
        .bind(computer_id)
        .execute(deps.pool)
        .await?;
    Ok(())
}

/// Delete retired member computers right after their
/// retirement commits (D9/D10): each deleted drops its
/// backup job; a failure brings the job forward.
pub async fn delete_retired(deps: &TeardownDeps<'_>, retired: &[Retired]) {
    for computer in retired {
        match delete_one_retired(deps, &computer.id).await {
        Ok(()) => {
            if let Err(error) =
                member_computers::forget_backup_job(deps.pool, &computer.id).await
            {
                tracing::warn!(error = %error, "backup cleanup job cancel failed");
            }
        }
        Err(error) => {
            tracing::error!(computer_id = %computer.id, %error, "member computer cleanup failed");
            if let Err(retry_error) = member_computers::retry_now(deps.pool, computer).await
            {
                tracing::warn!(error = %retry_error, "cleanup retry enqueue failed");
            }
        }
    }
    }
}

/// Destroy one bot with its work, computer and files
/// (D1-D10). Answers the groups the destroy dissolved.
pub async fn destroy_bot(
    deps: &TeardownDeps<'_>,
    bot: &LifecycleBot,
    by_user_id: &str,
    options: DestroyOptions,
) -> TeardownResult<DestroyOutcome> {
    // Seam: MSG-2 remove_for_bot (messaging installations).
    tracing::warn!(
        bot_id = %bot.id,
        "messaging installation removal seam (MSG-2 remove_for_bot)"
    );
    let routine_ids: Vec<String> =
        sqlx::query_scalar(r#"SELECT id FROM routines WHERE "botId" = $1 ORDER BY id"#)
        .bind(&bot.id)
        .fetch_all(deps.pool)
        .await?;
    let dedicated = rakazo_db::space_deletion::dedicated_computer(deps.pool, &bot.id).await?;
    if let Some(dedicated) = &dedicated
        && let Some(provider_ref) = &dedicated.provider_ref
    {
        let computer = ComputerRefRow {
            id: dedicated.id.clone(),
            space_id: dedicated.space_id.clone(),
            user_id: dedicated.user_id.clone(),
            kind: dedicated.kind.clone(),
            provider_ref: provider_ref.clone(),
            home_key: dedicated.home_key.clone(),
        };
        let call = deps.supervisor_call(&bot.space_id, &bot.user_id, &bot.id, &computer);
        if let Err(error) = deps.supervisor.destroy(&call).await {
            if options.strict {
                return Err(TeardownError::Sandbox(supervisor_message(&error)));
            }
            tracing::warn!(
                bot_id = %bot.id,
                error = %supervisor_message(&error),
                "dedicated sandbox destroy failed (lenient)"
            );
        }
    }
    let destroyed = rakazo_db::bot_lifecycle::destroy_bot_rows(
        deps.pool,
        bot,
        by_user_id,
        options.delete_memories,
    )
    .await?;
    if destroyed.already_removed {
        return Ok(DestroyOutcome {
            removed_group_ids: Vec::new(),
            already_removed: true,
        });
    }

    crate::run_stop::stop_runs(
        deps.pool,
        deps.supervisor,
        &bot.space_id,
        by_user_id,
        &destroyed.stopped,
    )
    .await;
    if let Err(error) =
        rakazo_db::run_teardown::expire_leases(deps.pool, &destroyed.stopped.run_ids).await
    {
        tracing::warn!(error = %error, "destroy lease expiry failed");
    }
    let mut job_keys: Vec<String> = destroyed
        .stopped
        .run_ids
        .iter()
        .map(|id| format!("run:{id}"))
        .collect();
    job_keys.extend(routine_ids.iter().map(|id| format!("routine:{id}")));
    cancel_jobs(deps.pool, &job_keys).await;
    // Seam: MTG-5 record_bot_retirements + retire (meeting
    // sessions of the bot and its dissolved groups).
    tracing::warn!(
        bot_id = %bot.id,
        "meeting retirement seam (MTG-5)"
    );
    for memory in &destroyed.memories {
        // Seam: MEM-8 purge_cleared_conversation.
        tracing::warn!(
            thread_id = %memory.thread_id,
            generation = memory.generation,
            "memory purge seam (MEM-8)"
        );
    }
    for key in &destroyed.artifact_keys {
        tracing::warn!(storage_key = %key, "bot file cleanup seam");
    }
    for secret in &destroyed.page_share_secrets {
        tracing::warn!(
            secret_id = %secret.id,
            "page share secret forget seam (vault store pending)"
        );
    }
    delete_retired(deps, &destroyed.retired_computers).await;
    if let Some(dedicated) = &dedicated {
        record_run_end(deps.pool, &dedicated.id, "deleted").await;
        remove_home_best_effort(deps, &dedicated.home_key);
    }
    remove_home_best_effort(deps, &bot.id);
    Ok(DestroyOutcome {
        removed_group_ids: destroyed.removed_group_ids,
        already_removed: false,
    })
}

fn remove_home_best_effort(deps: &TeardownDeps<'_>, home_key: &str) {
    match deps.data_dir {
        Some(data_dir) => {
            if let Err(error) = remove_agent_home(data_dir, home_key) {
                tracing::warn!(home_key, %error, "home removal failed");
            }
        }
        None => {
            tracing::warn!(home_key, "home removal seam (no data dir)");
        }
    }
}

/// Stop one running computer and mark it stopped with
/// the machine kept (B2's `stopRunning`): checkpoint
/// through the supervisor, clear the row, end its run.
/// One failure does not stop the others.
async fn stop_running(deps: &TeardownDeps<'_>, bot_id: &str, computer: &ComputerRefRow) {
    let call = deps.supervisor_call(
        &computer.space_id,
        &computer.user_id,
        bot_id,
        computer,
    );
    if let Err(error) = deps.supervisor.stop(&call).await {
        tracing::warn!(
            computer_id = %computer.id,
            error = %supervisor_message(&error),
            "computer stop failed"
        );
        return;
    }
    if let Err(error) = sqlx::query(
        r#"UPDATE computers
            SET state = 'stopped', "runningSince" = NULL
            WHERE id = $1 AND state = 'running' AND "providerRef" = $2"#,
    )
    .bind(&computer.id)
    .bind(&computer.provider_ref)
    .execute(deps.pool)
    .await
    {
        tracing::warn!(error = %error, "stopped computer mark failed");
        return;
    }
    record_run_end(deps.pool, &computer.id, "stopped").await;
}

/// An archive's after-commit half (B2): signals, job
/// cancels, screen release through the cancelled runs,
/// then each running member computer and the running
/// dedicated computer saved and stopped.
pub async fn after_archive(
    deps: &TeardownDeps<'_>,
    bot: &LifecycleBot,
    archived: &Archived,
) {
    space_changes::publish(deps.pool, &bot.space_id, SpaceChangeKind::Runs).await;
    space_changes::publish(deps.pool, &bot.space_id, SpaceChangeKind::Routines).await;
    let mut job_keys: Vec<String> = archived
        .stopped
        .run_ids
        .iter()
        .map(|id| format!("run:{id}"))
        .collect();
    job_keys.extend(
        archived
            .routine_ids
            .iter()
            .map(|id| format!("routine:{id}")),
    );
    cancel_jobs(deps.pool, &job_keys).await;
    crate::run_stop::stop_runs(
        deps.pool,
        deps.supervisor,
        &bot.space_id,
        &bot.user_id,
        &archived.stopped,
    )
    .await;
    for computer in &archived.running_member_computers {
        stop_running(deps, &bot.id, computer).await;
    }
    if let Some(dedicated) = &archived.dedicated {
        // Re-read: the archive transaction may have
        // marked it stopped already (TS currentDedicated).
        let current = sqlx::query(
            r#"SELECT state, "providerRef" IS NOT NULL AS provisioned FROM computers WHERE id = $1"#,
        )
        .bind(&dedicated.id)
        .fetch_optional(deps.pool)
        .await;
        let running = matches!(current, Ok(Some(row))
            if row.try_get::<String, _>("state").unwrap_or_default() == "running"
                && row.try_get::<bool, _>("provisioned").unwrap_or(false));
        if running {
            stop_running(deps, &bot.id, dedicated).await;
        }
    }
}
