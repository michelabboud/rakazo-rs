//! The stored computer row and its conditional writes
//! (TOOL-15): the claim stamp (`updatedAt`) fences every
//! write of one start, so each update names the state,
//! stamp, reference, kind and maintenance id read before
//! it and must hit exactly one row. TS:
//! `computer-lifecycle.ts` provision writes and
//! `packages/db/src/computers/computers.ts`.

use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{PgPool, Row as _};

use crate::error::Result;

/// One `computers` row as the lifecycle reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct ComputerRow {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
    pub kind: String,
    pub state: String,
    pub scope: String,
    pub home_key: String,
    pub provider_ref: Option<String>,
    pub home_revision: String,
    pub home_revision_at: Option<DateTime<Utc>>,
    pub maintenance_id: Option<String>,
    pub restore_pending: bool,
    pub screen_generation: i32,
    pub running_since: Option<DateTime<Utc>>,
    pub running_size: Option<String>,
    pub running_size_since: Option<DateTime<Utc>>,
    pub own_connection: bool,
    pub auto_recovered_at: Option<DateTime<Utc>>,
    pub control_holder: String,
    pub control_lease_id: Option<String>,
    pub control_lease_expires_at: Option<DateTime<Utc>>,
    pub control_bot_id: Option<String>,
    pub control_user_id: Option<String>,
    pub member_bot_id: Option<String>,
    pub updated_at: DateTime<Utc>,
}

const COLUMNS: &str = r#"id, "spaceId", "userId", kind, state, scope, "homeKey",
    "providerRef", "homeRevision", "homeRevisionAt", "maintenanceId",
    "restorePending", "screenGeneration", "runningSince", "runningSize",
    "runningSizeSince", "ownConnection", "autoRecoveredAt", "controlHolder",
    "controlLeaseId", "controlLeaseExpiresAt", "controlBotId", "controlUserId",
    "memberBotId", "updatedAt""#;

fn stamp(row: &sqlx::postgres::PgRow, column: &str) -> Result<Option<DateTime<Utc>>> {
    Ok(row
        .try_get::<Option<NaiveDateTime>, _>(column)?
        .map(|value| value.and_utc()))
}

fn row_to_computer(row: &sqlx::postgres::PgRow) -> Result<ComputerRow> {
    Ok(ComputerRow {
        id: row.try_get("id")?,
        space_id: row.try_get("spaceId")?,
        user_id: row.try_get("userId")?,
        kind: row.try_get("kind")?,
        state: row.try_get("state")?,
        scope: row.try_get("scope")?,
        home_key: row.try_get("homeKey")?,
        provider_ref: row.try_get("providerRef")?,
        home_revision: row.try_get("homeRevision")?,
        home_revision_at: stamp(row, "homeRevisionAt")?,
        maintenance_id: row.try_get("maintenanceId")?,
        restore_pending: row.try_get("restorePending")?,
        screen_generation: row.try_get("screenGeneration")?,
        running_since: stamp(row, "runningSince")?,
        running_size: row.try_get("runningSize")?,
        running_size_since: stamp(row, "runningSizeSince")?,
        own_connection: row.try_get("ownConnection")?,
        auto_recovered_at: stamp(row, "autoRecoveredAt")?,
        control_holder: row.try_get("controlHolder")?,
        control_lease_id: row.try_get("controlLeaseId")?,
        control_lease_expires_at: stamp(row, "controlLeaseExpiresAt")?,
        control_bot_id: row.try_get("controlBotId")?,
        control_user_id: row.try_get("controlUserId")?,
        member_bot_id: row.try_get("memberBotId")?,
        updated_at: stamp(row, "updatedAt")?.unwrap_or_default(),
    })
}

/// Read one computer row by id.
pub async fn computer_row(pool: &PgPool, computer_id: &str) -> Result<Option<ComputerRow>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM computers WHERE id = $1"
    )))
    .bind(computer_id)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(row_to_computer).transpose()
}

/// Read one computer row inside a caller transaction
/// (the runtime login cannot see rows pool-direct).
pub async fn computer_row_in(
    exec: &mut sqlx::PgConnection,
    computer_id: &str,
) -> Result<Option<ComputerRow>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM computers WHERE id = $1"
    )))
    .bind(computer_id)
    .fetch_optional(&mut *exec)
    .await?;
    row.as_ref().map(row_to_computer).transpose()
}

/// The placement ref a provider call needs (TS `toComputerRef`:
/// id is the provider ref, botId the home key).
impl ComputerRow {
    pub fn computer_ref(&self) -> rakazo_adapters::computers::ComputerRef {
        rakazo_adapters::computers::ComputerRef {
            id: self.provider_ref.clone().unwrap_or_default(),
            bot_id: self.home_key.clone(),
            kind: self.kind.clone(),
            provider_ref: self.provider_ref.clone().unwrap_or_default(),
            fresh: None,
            started: None,
            size: None,
            start_size: None,
            trial: None,
            own_connection: None,
        }
    }

    /// Whether this person may act on the control (TS
    /// `holdsUserControl`): the holder is who took control, or
    /// for a lease from before holders were recorded, the person
    /// the computer is kept for.
    pub fn holds_user_control(&self, user_id: &str) -> bool {
        let holder = self.control_user_id.as_deref().unwrap_or(&self.user_id);
        holder.is_empty() || holder == user_id
    }

    /// Whether a live user control lease stands (TS
    /// `hasActiveComputerControl`).
    pub fn has_active_control(&self, now: DateTime<Utc>) -> bool {
        self.control_holder == "user"
            && self.control_lease_id.is_some()
            && self
                .control_lease_expires_at
                .is_some_and(|expires| expires > now)
    }
}

/// TS `computerServesBot` as a WHERE fragment against the
/// `computers c` row: the bot linked to this computer, or
/// this being the member computer of the bot's private chat.
const SERVES_BOT: &str = r#"EXISTS (
        SELECT 1 FROM bots b
        WHERE b.id = $bot AND b."computerId" = c.id AND b."archivedAt" IS NULL)
    OR EXISTS (
        SELECT 1 FROM bots mb
        WHERE mb.id = $bot AND mb."archivedAt" IS NULL
          AND mb."conversationMode" = 'private'
          AND EXISTS (
            SELECT 1 FROM computers m
            WHERE m.id = c.id AND m.scope = 'member' AND m."memberBotId" = mb.id))"#;

/// Stamp the reuse of a confirmed-running computer (T15-5):
/// `updatedAt` and `runningSince` (the stretch's start when
/// the row had none), fenced on everything read before.
pub async fn retain_running(
    pool: &PgPool,
    observed: &ComputerRow,
    running_since: DateTime<Utc>,
    bot_id: Option<&str>,
) -> Result<bool> {
    let serves = SERVES_BOT.replace("$bot", "$8");
    let sql = format!(
        r#"UPDATE computers c SET "updatedAt" = $3, "runningSince" = $4
           WHERE c.id = $1 AND c.state = 'running'
             AND c."providerRef" = $2 AND c.kind = $5 AND c."screenGeneration" = $6
             AND c."maintenanceId" IS NOT DISTINCT FROM $7
             AND ($8::text IS NULL OR ({serves}))"#
    );
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&observed.id)
        .bind(observed.provider_ref.as_deref().unwrap_or_default())
        .bind(Utc::now())
        .bind(running_since)
        .bind(&observed.kind)
        .bind(observed.screen_generation)
        .bind(&observed.maintenance_id)
        .bind(bot_id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// How a reclaim claim treats live execution leases (TS
/// `heldByNobodyElse`): off for a plain claim, any live
/// lease blocks, or only leases but the caller's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseGuard {
    Off,
    NoneLive,
    ExceptOwn,
}

/// Claim the boot (T15-1/T15-8/T15-10): move the row to
/// `booting` under the observed stamp, reference and kind,
/// the observed `restorePending` and maintenance id, and
/// the bot the computer serves. `claim_stamp` is the new
/// token every later write of this start fences on.
#[allow(clippy::too_many_arguments)]
pub async fn claim_booting(
    pool: &PgPool,
    observed: &ComputerRow,
    match_stamp: Option<DateTime<Utc>>,
    match_previous_ref: bool,
    guard: LeaseGuard,
    excluding_lease: Option<(&str, i64)>,
    claim_stamp: DateTime<Utc>,
    bot_id: Option<&str>,
) -> Result<bool> {
    let serves = SERVES_BOT.replace("$bot", "$8");
    let sql = format!(
        r#"UPDATE computers c SET state = 'booting', "updatedAt" = $7
           WHERE c.id = $1 AND c.state = $2
             AND (NOT $13 OR c."updatedAt" = $9)
             AND (NOT $14 OR (c."providerRef" IS NOT DISTINCT FROM $3 AND c.kind = $4))
             AND c."restorePending" = $5
             AND c."maintenanceId" IS NOT DISTINCT FROM $6
             AND ($12 = 0 OR NOT EXISTS (
               SELECT 1 FROM computer_execution_leases el
               WHERE el."computerId" = $1 AND el."expiresAt" > $15
                 AND ($12 = 1 OR NOT (el."runId" = $10 AND el.fence = $11))))
             AND ($8::text IS NULL OR ({serves}))"#
    );
    let (guard_mode, owner, fence) = match guard {
        LeaseGuard::Off => (0, None, None),
        LeaseGuard::NoneLive => (1, None, None),
        LeaseGuard::ExceptOwn => (
            2,
            excluding_lease.map(|(owner, _)| owner.to_owned()),
            excluding_lease.map(|(_, fence)| fence),
        ),
    };
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&observed.id)
        .bind(&observed.state)
        .bind(&observed.provider_ref)
        .bind(&observed.kind)
        .bind(observed.restore_pending)
        .bind(&observed.maintenance_id)
        .bind(claim_stamp)
        .bind(bot_id)
        .bind(match_stamp)
        .bind(owner)
        .bind(fence)
        .bind(guard_mode)
        .bind(match_stamp.is_some())
        .bind(match_previous_ref)
        .bind(Utc::now())
        .execute(pool)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Mark the claimed boot's machine as needing its home
/// restored (T15-15), fenced on the claim stamp and the
/// observed previous reference.
pub async fn mark_restore_pending(
    pool: &PgPool,
    observed: &ComputerRow,
    claim_stamp: DateTime<Utc>,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE computers
           SET "restorePending" = true, "updatedAt" = $4
           WHERE id = $1 AND state = 'booting' AND "updatedAt" = $4
             AND "providerRef" IS NOT DISTINCT FROM $2 AND kind = $3
             AND "maintenanceId" IS NOT DISTINCT FROM $5"#,
    )
    .bind(&observed.id)
    .bind(&observed.provider_ref)
    .bind(&observed.kind)
    .bind(claim_stamp)
    .bind(&observed.maintenance_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Take the one automatic recovery a damaged computer gets
/// until a later save (T15-18): conditional on the observed
/// `autoRecoveredAt`, inside the booting claim.
pub async fn claim_auto_recovery(
    pool: &PgPool,
    computer_id: &str,
    claim_stamp: DateTime<Utc>,
    last_recovered_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE computers
           SET "autoRecoveredAt" = $4, "updatedAt" = $3
           WHERE id = $1 AND state = 'booting' AND "updatedAt" = $3
             AND "autoRecoveredAt" IS NOT DISTINCT FROM $2"#,
    )
    .bind(computer_id)
    .bind(last_recovered_at)
    .bind(claim_stamp)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// The activation write of a finished boot (T15-19): one
/// transaction stores the running machine and drops the
/// job that would remove it.
#[allow(clippy::too_many_arguments)]
pub async fn activate(
    pool: &PgPool,
    observed: &ComputerRow,
    claim_stamp: DateTime<Utc>,
    bot_id: Option<&str>,
    provider_ref: &str,
    kind: &str,
    own_connection: bool,
    running_since: DateTime<Utc>,
    running_size: Option<&str>,
    running_size_since: Option<DateTime<Utc>>,
    write_control: Option<(&str, bool)>,
    cleanup_job_key: &str,
) -> Result<bool> {
    let serves = SERVES_BOT.replace("$bot", "$6");
    let sql = format!(
        r#"UPDATE computers c SET state = 'running', "providerRef" = $7, kind = $8,
             "ownConnection" = $9, "restorePending" = false, "runningSince" = $10,
             "runningSize" = CASE WHEN $13 THEN $11 ELSE "runningSize" END,
             "runningSizeSince" = CASE WHEN $13 THEN $12 ELSE "runningSizeSince" END,
             "controlHolder" = CASE WHEN $14::text IS NULL THEN "controlHolder" ELSE $14 END,
             "controlLeaseId" = CASE WHEN $15 THEN NULL ELSE "controlLeaseId" END,
             "controlUserId" = CASE WHEN $15 THEN NULL ELSE "controlUserId" END,
             "controlLeaseExpiresAt" = CASE WHEN $15 THEN NULL ELSE "controlLeaseExpiresAt" END,
             "controlBotId" = CASE WHEN $15 THEN NULL ELSE "controlBotId" END
           WHERE c.id = $1 AND c.state = 'booting' AND c."updatedAt" = $5
             AND c."providerRef" IS NOT DISTINCT FROM $2 AND c.kind = $3
             AND c."maintenanceId" IS NOT DISTINCT FROM $4
             AND ($6::text IS NULL OR ({serves}))"#
    );
    let write_size = running_size.is_some();
    let (holder, clear_control) = match write_control {
        Some((holder, clear)) => (Some(holder.to_owned()), clear),
        None => (None, false),
    };
    let mut tx = pool.begin().await?;
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&observed.id)
        .bind(&observed.provider_ref)
        .bind(&observed.kind)
        .bind(&observed.maintenance_id)
        .bind(claim_stamp)
        .bind(bot_id)
        .bind(provider_ref)
        .bind(kind)
        .bind(own_connection)
        .bind(running_since)
        .bind(running_size)
        .bind(running_size_since)
        .bind(write_size)
        .bind(holder)
        .bind(clear_control)
        .execute(&mut *tx)
        .await?;
    let stored = done.rows_affected() == 1;
    if stored {
        crate::queue::PgJobQueue::cancel_in(&mut tx, cleanup_job_key).await?;
    }
    tx.commit().await?;
    Ok(stored)
}

/// The failure write of a boot (T15-23): the parked state,
/// a kept machine's reference when rollback could not
/// remove it, and the job record of a stored machine
/// dropped in the same transaction.
#[allow(clippy::too_many_arguments)]
pub async fn fail_write(
    pool: &PgPool,
    observed: &ComputerRow,
    claim_stamp: DateTime<Utc>,
    state: &str,
    kept: Option<(&str, &str, bool, bool)>,
    force_restore_pending: bool,
    release_control: bool,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let (kept_ref, kept_kind, kept_own, kept_restore) = match kept {
        Some((reference, kind, own, restore)) => (
            Some(reference.to_owned()),
            Some(kind.to_owned()),
            own,
            restore,
        ),
        None => (None, None, false, force_restore_pending),
    };
    let done = sqlx::query(
        r#"UPDATE computers SET state = $6,
             "providerRef" = CASE WHEN $7::text IS NULL THEN "providerRef" ELSE $7 END,
             kind = CASE WHEN $8::text IS NULL THEN kind ELSE $8 END,
             "ownConnection" = CASE WHEN $7::text IS NULL THEN "ownConnection" ELSE $9 END,
             "restorePending" = CASE WHEN $7::text IS NULL
               THEN (CASE WHEN $10 THEN true ELSE "restorePending" END)
               ELSE $11 END,
             "controlHolder" = CASE WHEN $12 THEN 'none' ELSE "controlHolder" END,
             "controlLeaseId" = CASE WHEN $12 THEN NULL ELSE "controlLeaseId" END,
             "controlUserId" = CASE WHEN $12 THEN NULL ELSE "controlUserId" END,
             "controlLeaseExpiresAt" = CASE WHEN $12 THEN NULL ELSE "controlLeaseExpiresAt" END,
             "controlBotId" = CASE WHEN $12 THEN NULL ELSE "controlBotId" END
           WHERE id = $1 AND state = 'booting' AND "updatedAt" = $4
             AND "providerRef" IS NOT DISTINCT FROM $2 AND kind = $3
             AND "maintenanceId" IS NOT DISTINCT FROM $5"#,
    )
    .bind(&observed.id)
    .bind(&observed.provider_ref)
    .bind(&observed.kind)
    .bind(claim_stamp)
    .bind(&observed.maintenance_id)
    .bind(state)
    .bind(&kept_ref)
    .bind(&kept_kind)
    .bind(kept_own)
    .bind(force_restore_pending)
    .bind(kept_restore)
    .bind(release_control)
    .execute(&mut *tx)
    .await?;
    let stored = done.rows_affected() == 1;
    if stored && let Some((reference, kind, _, _)) = kept {
        let key = format!(
            "computer.machine-cleanup:{}",
            serde_json::to_string(&vec![kind, reference]).expect("json strings")
        );
        crate::queue::PgJobQueue::cancel_in(&mut tx, &key).await?;
    }
    tx.commit().await?;
    Ok(stored)
}

/// Whether another run working on this computer holds a
/// live worker lease (TS `hasLiveForeignRunLease` over
/// `computerReplacementRuns` + `runsOnComputer`).
pub async fn has_live_foreign_run_lease(
    pool: &PgPool,
    computer: &ComputerRow,
    except_run_id: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let active: Vec<&str> = rakazo_core::runs::run_state::ACTIVE_RUN_STATUSES
        .iter()
        .map(|status| {
            use rakazo_contracts::ids::RunStatus;
            match status {
                RunStatus::Queued => "queued",
                RunStatus::Leased => "leased",
                RunStatus::Running => "running",
                RunStatus::WaitingInput => "waiting_input",
                RunStatus::WaitingTakeover => "waiting_takeover",
                RunStatus::Completed => "completed",
                RunStatus::Failed => "failed",
                RunStatus::Cancelled => "cancelled",
            }
        })
        .collect();
    let held: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
             SELECT 1 FROM runs r
             JOIN bots b ON b.id = r."botId"
             JOIN threads t ON t.id = r."threadId"
             LEFT JOIN messages sm ON sm.id = r."sourceMessageId"
             LEFT JOIN threads st ON st.id = sm."threadId"
             WHERE r.status = ANY($1::text[]) AND r."leaseExpiresAt" > $2
               AND (r.trigger <> 'helper' OR r."computerUseStartedAt" IS NOT NULL)
               AND ($3::text IS NULL OR r.id <> $3)
               AND CASE
                 WHEN $4::text <> 'member' THEN (
                   b."computerId" = $5
                   AND t."memberUserId" IS NULL
                   AND NOT (t."helperBotId" IS NOT NULL AND st."memberUserId" IS NOT NULL))
                 ELSE (r."botId" = $6 AND $6::text IS NOT NULL AND (
                   t."memberUserId" = $7
                   OR (t."helperBotId" IS NOT NULL AND st."memberUserId" = $7)))
               END)"#,
    )
    .bind(&active)
    .bind(now)
    .bind(except_run_id)
    .bind(&computer.scope)
    .bind(&computer.id)
    .bind(&computer.member_bot_id)
    .bind(&computer.user_id)
    .fetch_one(pool)
    .await?;
    Ok(held)
}

/// Ids of the space's deleted bots (TS `botDeletion` rows),
/// for the team-folder cleanup on boot.
pub async fn deleted_bot_ids(pool: &PgPool, space_id: &str) -> Result<Vec<String>> {
    let ids = sqlx::query_scalar("SELECT id FROM bot_deletions WHERE \"spaceId\" = $1")
        .bind(space_id)
        .fetch_all(pool)
        .await?;
    Ok(ids)
}

/// The (bot, thread) pairs a running announcement goes to
/// (TS `announceComputerStatus`): each bot linked to the
/// computer and its own thread.
pub async fn announce_targets(
    pool: &PgPool,
    computer_id: &str,
    space_id: &str,
) -> Result<Vec<(String, String)>> {
    let rows = sqlx::query(
        r#"SELECT b.id AS bot_id,
             (SELECT t.id FROM threads t
              WHERE t."botId" = b.id AND t."spaceId" = $2
              ORDER BY t."createdAt" ASC, t.id ASC LIMIT 1) AS thread_id
           FROM bots b WHERE b."computerId" = $1"#,
    )
    .bind(computer_id)
    .bind(space_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let bot_id: String = row.try_get("bot_id").ok()?;
            let thread_id: Option<String> = row.try_get("thread_id").ok()?;
            thread_id.map(|thread_id| (bot_id, thread_id))
        })
        .collect())
}

/// Whether another bot holds a live execution lease on
/// this computer (TS `hasForeignExecutionLease`).
pub async fn has_foreign_execution_lease(
    pool: &PgPool,
    computer_id: &str,
    except_bot_id: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let held: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
             SELECT 1 FROM computer_execution_leases
             WHERE "computerId" = $1 AND "botId" <> $2 AND "expiresAt" > $3)"#,
    )
    .bind(computer_id)
    .bind(except_bot_id)
    .bind(now)
    .fetch_one(pool)
    .await?;
    Ok(held)
}

/// Whether any live execution lease stands on this
/// computer (the replace claim's in-use recheck under its
/// own maintenance reservation).
pub async fn any_live_execution_lease(
    pool: &PgPool,
    computer_id: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let held: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
             SELECT 1 FROM computer_execution_leases
             WHERE "computerId" = $1 AND "expiresAt" > $2)"#,
    )
    .bind(computer_id)
    .bind(now)
    .fetch_one(pool)
    .await?;
    Ok(held)
}

/// Expire one bot's execution leases on this computer
/// (TS `expireComputerExecutionLeases` epoch expiry).
pub async fn expire_execution_leases(pool: &PgPool, computer_id: &str, bot_id: &str) -> Result<()> {
    sqlx::query(
        r#"UPDATE computer_execution_leases
           SET "expiresAt" = timestamp '1970-01-01 00:00:00', "updatedAt" = now()
           WHERE "computerId" = $1 AND "botId" = $2"#,
    )
    .bind(computer_id)
    .bind(bot_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Record a saved home revision (T27-5): `updatedAt` keeps
/// its value, so a running claim is not disturbed.
pub async fn record_home_revision(
    pool: &PgPool,
    computer_id: &str,
    revision: &str,
    at: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(r#"UPDATE computers SET "homeRevision" = $2, "homeRevisionAt" = $3 WHERE id = $1"#)
        .bind(computer_id)
        .bind(revision)
        .bind(at)
        .execute(pool)
        .await?;
    Ok(())
}

/// Record a saved home revision inside a replace claim
/// (T27-11), keeping the claim stamp as `updatedAt`.
pub async fn record_home_revision_claimed(
    pool: &PgPool,
    computer_id: &str,
    stamp: DateTime<Utc>,
    revision: &str,
    at: DateTime<Utc>,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE computers
           SET "homeRevision" = $3, "homeRevisionAt" = $4, "updatedAt" = $2
           WHERE id = $1 AND state = 'suspending' AND "updatedAt" = $2"#,
    )
    .bind(computer_id)
    .bind(stamp)
    .bind(revision)
    .bind(at)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Claim a stop (T27-6): `running → suspending` under a
/// new stamp, fenced on the observed state, reference and
/// kind, with no maintenance and no foreign execution
/// lease. Booting/suspending/quarantined refuse.
pub async fn claim_suspending_stop(
    pool: &PgPool,
    observed: &ComputerRow,
    stamp: DateTime<Utc>,
    except_bot_id: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE computers SET state = 'suspending', "updatedAt" = $5
           WHERE id = $1 AND state = $2
             AND state NOT IN ('booting', 'suspending', 'quarantined')
             AND "providerRef" IS NOT DISTINCT FROM $3 AND kind = $4
             AND "maintenanceId" IS NULL
             AND NOT EXISTS (
               SELECT 1 FROM computer_execution_leases l
               WHERE l."computerId" = $1 AND l."botId" <> $6 AND l."expiresAt" > $7)"#,
    )
    .bind(&observed.id)
    .bind(&observed.state)
    .bind(&observed.provider_ref)
    .bind(&observed.kind)
    .bind(stamp)
    .bind(except_bot_id)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Settle a stop (T27-6): the stopped values with a kept
/// machine and released control, fenced on the claim.
pub async fn settle_stop(
    pool: &PgPool,
    computer_id: &str,
    stamp: DateTime<Utc>,
    provider_ref: Option<&str>,
    kind: &str,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE computers
           SET state = 'stopped', "runningSince" = NULL,
             "controlHolder" = 'none', "controlLeaseId" = NULL,
             "controlUserId" = NULL, "controlLeaseExpiresAt" = NULL,
             "controlBotId" = NULL
           WHERE id = $1 AND state = 'suspending' AND "updatedAt" = $2
             AND "providerRef" IS NOT DISTINCT FROM $3 AND kind = $4"#,
    )
    .bind(computer_id)
    .bind(stamp)
    .bind(provider_ref)
    .bind(kind)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Hand a stop claim back (T27-6): the row returns to the
/// state the claim read, under the claim stamp.
pub async fn revert_suspending(
    pool: &PgPool,
    computer_id: &str,
    stamp: DateTime<Utc>,
    state: &str,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE computers SET state = $3
           WHERE id = $1 AND state = 'suspending' AND "updatedAt" = $2"#,
    )
    .bind(computer_id)
    .bind(stamp)
    .bind(state)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// The outcome of a replace claim (T27-7/T27-8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplaceClaim {
    Claimed,
    Busy,
    SpaceDeleting,
}

/// The control fields a handed-back takeover held before
/// the claim, restored when the claim is given back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviousControl {
    pub lease_id: Option<String>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub bot_id: Option<String>,
    pub user_id: Option<String>,
}

/// Claim a replacement (T27-7 to T27-9): one transaction
/// takes the space lock first (a deleting space refuses),
/// then moves the row to `suspending` under the claim
/// stamp, fenced on the observed state, maintenance id,
/// boot/suspend stamp and control, with no foreign
/// execution lease. A handed-back takeover releases its
/// control in the same write.
#[allow(clippy::too_many_arguments)]
pub async fn claim_replace(
    pool: &PgPool,
    observed: &ComputerRow,
    stamp: DateTime<Utc>,
    bot_id: &str,
    hand_back: bool,
    require_assigned_bot: bool,
    now: DateTime<Utc>,
) -> Result<ReplaceClaim> {
    let mut tx = pool.begin().await?;
    let takes_work = crate::bot_messages::space_takes_work(&mut tx, &observed.space_id)
        .await
        .map_err(|error| crate::error::DbError::Message(error.to_string()))?;
    if !takes_work {
        tx.rollback().await?;
        return Ok(ReplaceClaim::SpaceDeleting);
    }
    let serves = SERVES_BOT.replace("$bot", "$5");
    let release_fields = if hand_back {
        r#", "controlHolder" = 'none', "controlLeaseId" = NULL,
             "controlUserId" = NULL, "controlLeaseExpiresAt" = NULL,
             "controlBotId" = NULL"#
    } else {
        ""
    };
    let control_where = if hand_back {
        r#"AND c."controlHolder" = 'user' AND c."controlBotId" = $5
             AND c."controlLeaseId" IS NOT DISTINCT FROM $6"#
    } else {
        r#"AND (c."controlHolder" <> 'user' OR c."controlLeaseId" IS NULL
             OR c."controlLeaseExpiresAt" IS NULL OR c."controlLeaseExpiresAt" <= $7)"#
    };
    let stamp_guard = if matches!(observed.state.as_str(), "booting" | "suspending") {
        r#"AND c."updatedAt" = $8"#
    } else {
        ""
    };
    let assigned_guard = if require_assigned_bot {
        format!(r#"AND ({serves})"#)
    } else {
        String::new()
    };
    let sql = format!(
        r#"UPDATE computers c SET state = 'suspending', "updatedAt" = $4{release_fields}
           WHERE c.id = $1 AND c.state = $2
             AND c."maintenanceId" IS NOT DISTINCT FROM $3
             {stamp_guard}
             AND NOT EXISTS (
               SELECT 1 FROM computer_execution_leases el
               WHERE el."computerId" = $1 AND el."botId" <> $5 AND el."expiresAt" > $7)
             {control_where}
             {assigned_guard}"#
    );
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&observed.id)
        .bind(&observed.state)
        .bind(&observed.maintenance_id)
        .bind(stamp)
        .bind(bot_id)
        .bind(&observed.control_lease_id)
        .bind(now)
        .bind(observed.updated_at)
        .execute(&mut *tx)
        .await?;
    if done.rows_affected() == 1 {
        tx.commit().await?;
        Ok(ReplaceClaim::Claimed)
    } else {
        tx.rollback().await?;
        Ok(ReplaceClaim::Busy)
    }
}

/// Settle a replacement teardown (T27-13): the stopped
/// values for a gone machine with control released and
/// the recovery and disk readings cleared, under the
/// claim stamp and maintenance id.
pub async fn settle_replace(
    pool: &PgPool,
    computer_id: &str,
    stamp: DateTime<Utc>,
    maintenance_id: Option<&str>,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE computers
           SET state = 'stopped', "runningSince" = NULL, "providerRef" = NULL,
             "controlHolder" = 'none', "controlLeaseId" = NULL,
             "controlUserId" = NULL, "controlLeaseExpiresAt" = NULL,
             "controlBotId" = NULL, "autoRecoveredAt" = NULL,
             "diskUsedBytes" = NULL, "diskFreeBytes" = NULL,
             "diskDismissedPercent" = NULL, "updatedAt" = $2
           WHERE id = $1 AND state = 'suspending' AND "updatedAt" = $2
             AND "maintenanceId" IS NOT DISTINCT FROM $3"#,
    )
    .bind(computer_id)
    .bind(stamp)
    .bind(maintenance_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Give a replace claim back (T27-9): the previous state
/// and, for a handed-back takeover, its control fields.
pub async fn release_replace_claim(
    pool: &PgPool,
    computer_id: &str,
    stamp: DateTime<Utc>,
    previous_state: &str,
    previous_control: Option<&PreviousControl>,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE computers
           SET state = $3,
             "controlHolder" = CASE WHEN $4::text IS NULL THEN "controlHolder" ELSE 'user' END,
             "controlLeaseId" = CASE WHEN $4::text IS NULL THEN "controlLeaseId" ELSE $5 END,
             "controlLeaseExpiresAt" = CASE WHEN $4::text IS NULL THEN "controlLeaseExpiresAt" ELSE $6 END,
             "controlBotId" = CASE WHEN $4::text IS NULL THEN "controlBotId" ELSE $7 END,
             "controlUserId" = CASE WHEN $4::text IS NULL THEN "controlUserId" ELSE $8 END
           WHERE id = $1 AND state = 'suspending' AND "updatedAt" = $2"#,
    )
    .bind(computer_id)
    .bind(stamp)
    .bind(previous_state)
    .bind(previous_control.map(|_| "user"))
    .bind(previous_control.and_then(|c| c.lease_id.as_deref()))
    .bind(previous_control.and_then(|c| c.lease_expires_at))
    .bind(previous_control.and_then(|c| c.bot_id.as_deref()))
    .bind(previous_control.and_then(|c| c.user_id.as_deref()))
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Land a failed replacement's state (T27-13's catch):
/// quarantined stays, a never-torn-down running computer
/// goes back to running, everything else is error.
pub async fn fail_replace_state(
    pool: &PgPool,
    computer_id: &str,
    stamp: DateTime<Utc>,
    maintenance_id: Option<&str>,
    state: &str,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE computers SET state = $4
           WHERE id = $1 AND "updatedAt" = $2
             AND "maintenanceId" IS NOT DISTINCT FROM $3"#,
    )
    .bind(computer_id)
    .bind(stamp)
    .bind(maintenance_id)
    .bind(state)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}
