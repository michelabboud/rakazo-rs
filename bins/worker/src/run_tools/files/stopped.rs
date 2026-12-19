//! Reading a stopped computer's files without
//! starting it (TOOL-16 T16-8): the provider's kept
//! snapshot answers while the computer stays
//! suspended, under the same path guards and the
//! unchanged-row recheck TS applies. TS:
//! `run-stopped-file.ts`. The remote-disk home
//! branch lands with the stored-home decision
//! (TOOL-41/42); until then only the provider
//! snapshot can answer.

use chrono::DateTime;
use chrono::Utc;
use sqlx::Row;

use rakazo_adapters::computer_providers::sandbox_kind_capabilities;
use rakazo_adapters::computers::{ComputerFileEntry, ComputerRef, SandboxError, SandboxProvider};
use rakazo_core::workspace_paths::{normalize, team_bot_workspace_directory};

use super::super::context::RunToolContext;

struct Suspended {
    id: String,
    kind: String,
    scope: String,
    home_key: String,
    provider_ref: String,
    home_revision: String,
    home_revision_at: Option<DateTime<Utc>>,
    screen_generation: i32,
    home_disk_id: Option<String>,
}

fn stamp(row: &sqlx::postgres::PgRow, column: &str) -> Option<DateTime<Utc>> {
    row.try_get::<Option<chrono::NaiveDateTime>, _>(column)
        .ok()
        .flatten()
        .map(|value| value.and_utc())
}

fn suspended_row(row: &sqlx::postgres::PgRow) -> Option<Suspended> {
    Some(Suspended {
        id: row.try_get("id").ok()?,
        kind: row.try_get("kind").ok()?,
        scope: row.try_get("scope").ok()?,
        home_key: row.try_get("homeKey").ok()?,
        provider_ref: row.try_get("providerRef").ok()?,
        home_revision: row.try_get("homeRevision").ok()?,
        home_revision_at: stamp(row, "homeRevisionAt"),
        screen_generation: row.try_get("screenGeneration").ok()?,
        home_disk_id: row.try_get("homeDiskId").ok()?,
    })
}

/// TS `computerServesBot`: the bot's linked computer,
/// or its member computer in a private conversation.
const SERVES_BOT: &str = r#"(
        EXISTS (SELECT 1 FROM bots b WHERE b."computerId" = c.id
                AND b.id = $2 AND b."archivedAt" IS NULL)
        OR EXISTS (SELECT 1 FROM bots b WHERE c.scope = 'member'
                AND c."memberBotId" = b.id AND b.id = $2
                AND b."archivedAt" IS NULL AND b."conversationMode" = 'private')
    )"#;

const STATE_FILTER: &str = r#"c.state = 'suspended' AND c."providerRef" IS NOT NULL
    AND c."restorePending" = false AND c."maintenanceId" IS NULL
    AND c."controlLeaseId" IS NULL"#;

/// The suspended row for this bot's computer (TS
/// `loadStoppedComputerForRead`, provider branch):
/// never once the computer started for this run.
async fn load_suspended(ctx: &RunToolContext) -> Option<Suspended> {
    let computer = ctx.computer.as_ref()?;
    if computer.started().is_some() {
        return None;
    }
    let sql = format!(
        r#"SELECT c.id, c.kind, c.scope, c."homeKey", c."providerRef", c."homeRevision",
           c."homeRevisionAt", c."screenGeneration", c."homeDiskId"
           FROM computers c
           WHERE c."spaceId" = $1 AND {STATE_FILTER} AND {SERVES_BOT}
           ORDER BY c."createdAt" DESC LIMIT 1"#
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&ctx.run.space_id)
        .bind(&ctx.run.bot_id)
        .fetch_optional(&ctx.deps.pool)
        .await
        .ok()
        .flatten()?;
    let suspended = suspended_row(&row)?;
    // The provider snapshot answers only for kinds
    // that keep stopped files readable.
    if sandbox_kind_capabilities(&suspended.kind)
        .read_stopped_files
        .unwrap_or(false)
    {
        Some(suspended)
    } else {
        None
    }
}

/// Whether the row still reads as it did before the
/// snapshot read (TS `unchanged`): a wake, reset or
/// migration in between discards the answer.
async fn unchanged(ctx: &RunToolContext, observed: &Suspended) -> bool {
    let sql = format!(
        r#"SELECT c.id FROM computers c
           WHERE c."spaceId" = $1 AND {STATE_FILTER} AND {SERVES_BOT}
             AND c."homeDiskId" IS NOT DISTINCT FROM $3
             AND c."providerRef" = $4
             AND c."screenGeneration" = $5
             AND c."homeRevision" = $6
             AND c."homeRevisionAt" IS NOT DISTINCT FROM $7
           LIMIT 1"#
    );
    let found = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&ctx.run.space_id)
        .bind(&ctx.run.bot_id)
        .bind(&observed.home_disk_id)
        .bind(&observed.provider_ref)
        .bind(observed.screen_generation)
        .bind(&observed.home_revision)
        .bind(observed.home_revision_at)
        .fetch_optional(&ctx.deps.pool)
        .await
        .ok()
        .flatten();
    found.is_some()
}

fn reference(suspended: &Suspended) -> ComputerRef {
    ComputerRef {
        id: suspended.provider_ref.clone(),
        bot_id: suspended.home_key.clone(),
        kind: suspended.kind.clone(),
        provider_ref: suspended.provider_ref.clone(),
        fresh: None,
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    }
}

fn saved_at(suspended: &Suspended) -> Option<String> {
    if suspended.home_revision == "empty" {
        None
    } else {
        suspended.home_revision_at.map(|at| at.to_rfc3339())
    }
}

/// Ordinary files only (TS guards): the snapshot
/// predates the start-time attachment copies, so
/// `attachments` never answers from it, and on a
/// team computer only this bot's home or `shared/`.
fn read_guard(ctx: &RunToolContext, suspended: &Suspended, path: &str) -> Option<String> {
    let path = normalize(path).ok()?;
    if path.is_empty() || path.split('/').any(|segment| segment == "attachments") {
        return None;
    }
    if suspended.scope == "team" {
        let bot_dir = team_bot_workspace_directory(&ctx.run.bot_id).ok()?;
        if !path.starts_with(&format!("{bot_dir}/")) && !path.starts_with("shared/") {
            return None;
        }
    }
    Some(path)
}

fn list_guard(ctx: &RunToolContext, suspended: &Suspended, path: &str) -> Option<String> {
    let path = normalize(path).ok()?;
    if path.split('/').any(|segment| segment == "attachments") {
        return None;
    }
    if suspended.scope == "team" {
        let bot_dir = team_bot_workspace_directory(&ctx.run.bot_id).ok()?;
        if path != bot_dir
            && !path.starts_with(&format!("{bot_dir}/"))
            && path != "shared"
            && !path.starts_with("shared/")
        {
            return None;
        }
    }
    Some(path)
}

fn stopped_adapter(ctx: &RunToolContext) -> rakazo_adapters::types::AdapterContext {
    let mut adapter = rakazo_adapters::types::AdapterContext::new(
        format!("{}:computer", ctx.run.run_id),
        ctx.run.space_id.clone(),
        ctx.run.user_id.clone(),
    );
    adapter.bot_id = Some(ctx.run.bot_id.clone());
    adapter.run_id = Some(ctx.run.run_id.clone());
    adapter.signal = ctx.signal.clone();
    adapter
}

/// List a stopped computer's folder without starting
/// it. `None` means the caller starts the computer.
pub async fn list_stopped(
    ctx: &RunToolContext,
    stored_path: &str,
) -> Option<Vec<ComputerFileEntry>> {
    let computer = ctx.computer.as_ref()?;
    let suspended = load_suspended(ctx).await?;
    let path = list_guard(ctx, &suspended, stored_path)?;
    let reference = reference(&suspended);
    let saved = saved_at(&suspended);
    let adapter = stopped_adapter(ctx);
    let result = computer
        .sandbox()
        .list_stopped_files(&reference, &path, &adapter, saved.as_deref())
        .await?
        .ok()??;
    if ctx.signal.is_aborted() || !unchanged(ctx, &suspended).await {
        return None;
    }
    tracing::info!(computer_id = %suspended.id, "computer.file_list_without_wake");
    Some(result)
}

/// Read a stopped computer's file without starting
/// it. `None` means the caller starts the computer;
/// a too-large answer rides out as `Err` for the
/// caller to name (TS rethrows `SandboxFileTooLargeError`).
pub async fn read_stopped(
    ctx: &RunToolContext,
    stored_path: &str,
    max_bytes: u64,
) -> Option<Result<Vec<u8>, SandboxError>> {
    let computer = ctx.computer.as_ref()?;
    let suspended = load_suspended(ctx).await?;
    let path = read_guard(ctx, &suspended, stored_path)?;
    let reference = reference(&suspended);
    let saved = saved_at(&suspended);
    let adapter = stopped_adapter(ctx);
    let outcome = computer
        .sandbox()
        .read_stopped_file(&reference, &path, &adapter, max_bytes, saved.as_deref())
        .await?;
    let bytes = match outcome {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return None,
        Err(error @ SandboxError::FileTooLarge { .. }) => return Some(Err(error)),
        Err(_) => return None,
    };
    if ctx.signal.is_aborted() || !unchanged(ctx, &suspended).await {
        return None;
    }
    tracing::info!(computer_id = %suspended.id, "computer.file_read_without_wake");
    Some(Ok(bytes))
}
