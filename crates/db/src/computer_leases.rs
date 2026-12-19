//! Execution leases on shared computers (TOOL-43):
//! taking, renewing, holding and releasing a run's claim
//! on a bot's computer, and the dedicated screen fence.
//! TS: `acquireComputerExecutionLease`,
//! `acquireDedicatedScreenLeaseFence`, `lockOwnedRun`,
//! `validateAcquiredComputerLease` and the renew/hold/
//! release pair in `computer-lifecycle.ts`, with expiry
//! from `packages/db/src/computers/computers.ts`.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use crate::error::{DbError, Result};

/// How long a run holds a computer without renewing (TS
/// `EXECUTION_LEASE_MS`).
pub const EXECUTION_LEASE_MS: i64 = 5 * 60_000;

/// One run's claim on one bot's computer. The fence only
/// grows while the row lives; release expires the row in
/// place so the next taker increments it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionLease {
    pub computer_id: String,
    pub bot_id: String,
    pub run_id: String,
    pub fence: i64,
}

/// Taking a lease: held, busy (retry later), or the
/// computer is not a shared one and needs no lease.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeaseAcquire {
    Held(ExecutionLease),
    Busy,
    NotTeam,
}

/// The worker claim a run lease is taken under (TS
/// `{ workerId, runFence }`): `fence` is `runs."leaseFence"`.
#[derive(Clone, Copy, Debug)]
pub struct OwnedRun<'a> {
    pub worker_id: &'a str,
    pub fence: i32,
}

/// What one wait look found about the bot and its
/// computer (T43-6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitState {
    pub bot_exists: bool,
    pub switching: bool,
    pub serves: bool,
}

fn is_unique(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

fn row_not_found() -> DbError {
    DbError::Sqlx(sqlx::Error::RowNotFound)
}

/// Whether a lifecycle claim stamp is abandoned (TS
/// `isAbandonedLifecycleClaim`): at least one execution
/// lease period old.
fn abandoned(stamp: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now.signed_duration_since(stamp).num_milliseconds() >= EXECUTION_LEASE_MS
}

/// Whether the row is a live suspend in progress (TS
/// `isLiveSuspending`).
fn live_suspending(state: &str, stamp: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    state == "suspending" && !abandoned(stamp, now)
}

/// Prove the caller still owns its run and let a person's
/// run go first (TS `lockOwnedRun`): locks the run row
/// `SKIP LOCKED`, so a row nobody can lock reads as busy.
/// Background work yields when a person's run waits for
/// the same computer and holds no live lease of its own.
async fn lock_owned_run(
    tx: &mut PgConnection,
    computer_id: &str,
    bot_id: &str,
    run_id: &str,
    owned: OwnedRun<'_>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let people: Vec<String> = rakazo_core::runs::run_state::PERSON_RUN_TRIGGERS
        .iter()
        .map(|trigger| (*trigger).to_owned())
        .collect();
    let row: Option<bool> = sqlx::query_scalar(
        r#"SELECT (
             trigger <> ALL($1::text[])
             AND NOT EXISTS (
               SELECT 1 FROM computer_execution_leases
               WHERE "computerId" = $2 AND "botId" = $3 AND "runId" = $4
                 AND "expiresAt" > $5)
             AND EXISTS (
               SELECT 1 FROM runs waiting
               WHERE waiting."botId" = $3
                 AND waiting.id <> $4
                 AND waiting.status = 'running'
                 AND waiting.trigger = ANY($1::text[])
                 AND waiting."computerUseStartedAt" IS NOT NULL
                 AND waiting."leaseExpiresAt" > $5
                 AND EXISTS (
                   SELECT 1 FROM bots b
                   JOIN threads t ON t.id = waiting."threadId"
                   LEFT JOIN messages sm ON sm.id = waiting."sourceMessageId" AND t."helperBotId" IS NOT NULL
                   LEFT JOIN threads st ON st.id = sm."threadId"
                   LEFT JOIN computers m ON m.scope = 'member' AND m."memberBotId" = b.id
                     AND m."userId" = COALESCE(t."memberUserId", st."memberUserId")
                   WHERE b.id = waiting."botId"
                     AND CASE
                       WHEN b."conversationMode" = 'private'
                         AND COALESCE(t."memberUserId", st."memberUserId") IS NOT NULL
                       THEN m.id = $2
                       ELSE b."computerId" = $2
                     END)
               AND NOT EXISTS (
                 SELECT 1 FROM computer_execution_leases
                 WHERE "computerId" = $2 AND "botId" = $3 AND "runId" = waiting.id
                   AND "expiresAt" > $5))
           ) AS "yieldsToPerson"
           FROM runs
           WHERE id = $4 AND "botId" = $3 AND status = 'running'
             AND "leaseOwner" = $6 AND "leaseFence" = $7 AND "leaseExpiresAt" > $5
           FOR UPDATE SKIP LOCKED"#,
    )
    .bind(&people)
    .bind(computer_id)
    .bind(bot_id)
    .bind(run_id)
    .bind(now)
    .bind(owned.worker_id)
    .bind(owned.fence)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(matches!(row, Some(false)))
}

/// Re-read the computer inside the claim transaction and
/// refuse while another claim is live (TS
/// `validateAcquiredComputerLease`).
async fn validate_acquired(
    tx: &mut PgConnection,
    lease: &ExecutionLease,
    owns_run: bool,
    now: DateTime<Utc>,
) -> Result<bool> {
    let row: Option<(String, Option<String>, chrono::NaiveDateTime)> = sqlx::query_as(
        r#"SELECT state, "maintenanceId", "updatedAt" FROM computers WHERE id = $1"#,
    )
    .bind(&lease.computer_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((state, maintenance, updated_at)) = row else {
        return Err(row_not_found());
    };
    let updated_at = updated_at.and_utc();
    if maintenance.as_deref().is_some_and(|id| id != lease.run_id) {
        return Ok(false);
    }
    if state != "booting" && state != "suspending" {
        return Ok(true);
    }
    if !abandoned(updated_at, now) {
        return Ok(state != "booting" && owns_run);
    }
    // Serialize admission on a stale claim so two waiters
    // cannot each commit a lease blocking the other's recovery.
    let locked: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM computers
           WHERE id = $1 AND state = $2 AND "updatedAt" = $3
           FOR NO KEY UPDATE SKIP LOCKED"#,
    )
    .bind(&lease.computer_id)
    .bind(&state)
    .bind(updated_at)
    .fetch_optional(&mut *tx)
    .await?;
    if locked.is_none() {
        return Ok(false);
    }
    let eligible: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
             SELECT 1 FROM computers c
             WHERE c.id = $1
               AND NOT EXISTS (
                 SELECT 1 FROM computer_execution_leases l
                 WHERE l."computerId" = $1 AND l."expiresAt" > $2
                   AND NOT (l."runId" = $3 AND l.fence = $4)))"#,
    )
    .bind(&lease.computer_id)
    .bind(now)
    .bind(&lease.run_id)
    .bind(lease.fence)
    .fetch_one(&mut *tx)
    .await?;
    Ok(eligible)
}

/// Take the shared computer's execution lease for one
/// bot (T43-1 to T43-4). `owned` is the run's worker
/// claim; without one (an API operation) only a new or
/// expired lease may be taken, never a live same-run one.
pub async fn acquire_execution_lease(
    pool: &PgPool,
    computer_id: &str,
    bot_id: &str,
    run_id: &str,
    owned: Option<OwnedRun<'_>>,
    now: DateTime<Utc>,
) -> Result<LeaseAcquire> {
    let pre: Option<(String, Option<String>, String, chrono::NaiveDateTime)> = sqlx::query_as(
        r#"SELECT scope, "maintenanceId", state, "updatedAt" FROM computers WHERE id = $1"#,
    )
    .bind(computer_id)
    .fetch_optional(pool)
    .await?;
    let Some((scope, maintenance, state, stamp)) = pre else {
        return Err(row_not_found());
    };
    let stamp = stamp.and_utc();
    if maintenance.as_deref().is_some_and(|id| id != run_id) {
        return Ok(LeaseAcquire::Busy);
    }
    if scope != "team" {
        return Ok(LeaseAcquire::NotTeam);
    }
    // A lease taken while the computer goes to sleep turns
    // the sleep back after its checkpoint; API operations
    // have no executing run that could, so they wait.
    if owned.is_none() && live_suspending(&state, stamp, now) {
        return Ok(LeaseAcquire::Busy);
    }
    let expires_at = now + chrono::Duration::milliseconds(EXECUTION_LEASE_MS);
    let mut tx: Transaction<'_, Postgres> = pool.begin().await?;
    if let Some(run) = owned {
        let assigned: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM bots
               WHERE id = $1 AND "computerId" = $2 AND "computerSwitching" = false
               FOR UPDATE SKIP LOCKED"#,
        )
        .bind(bot_id)
        .bind(computer_id)
        .fetch_optional(&mut *tx)
        .await?;
        if assigned.is_none() {
            tx.rollback().await.ok();
            return Ok(LeaseAcquire::Busy);
        }
        if !lock_owned_run(&mut tx, computer_id, bot_id, run_id, run, now).await? {
            tx.rollback().await.ok();
            return Ok(LeaseAcquire::Busy);
        }
        sqlx::query(r#"UPDATE runs SET "computerUseStartedAt" = $1 WHERE id = $2"#)
            .bind(now)
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
    }
    let reclaimed: Option<i32> = sqlx::query_scalar(
        r#"UPDATE computer_execution_leases
           SET "runId" = $3, "expiresAt" = $4, fence = fence + 1, "updatedAt" = $5
           WHERE "computerId" = $1 AND "botId" = $2
             AND ("expiresAt" < $6 OR ("runId" = $3 AND $7))
           RETURNING fence"#,
    )
    .bind(computer_id)
    .bind(bot_id)
    .bind(run_id)
    .bind(expires_at)
    .bind(now)
    .bind(now)
    .bind(owned.is_some())
    .fetch_optional(&mut *tx)
    .await?;
    let fence = match reclaimed {
        Some(fence) => i64::from(fence),
        None => {
            let created = sqlx::query(
                r#"INSERT INTO computer_execution_leases
                     (id, "computerId", "botId", "runId", fence, "expiresAt", "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, 1, $5, $6, $6)"#,
            )
            .bind(crate::chat_blocks::new_id("lease"))
            .bind(computer_id)
            .bind(bot_id)
            .bind(run_id)
            .bind(expires_at)
            .bind(now)
            .execute(&mut *tx)
            .await;
            match created {
                Ok(_) => 1,
                Err(error) if is_unique(&error) => {
                    tx.rollback().await.ok();
                    return Ok(LeaseAcquire::Busy);
                }
                Err(error) => return Err(DbError::Sqlx(error)),
            }
        }
    };
    let lease = ExecutionLease {
        computer_id: computer_id.to_owned(),
        bot_id: bot_id.to_owned(),
        run_id: run_id.to_owned(),
        fence,
    };
    if !validate_acquired(&mut tx, &lease, owned.is_some(), now).await? {
        tx.rollback().await.ok();
        return Ok(LeaseAcquire::Busy);
    }
    tx.commit().await?;
    Ok(LeaseAcquire::Held(lease))
}

/// The dedicated screen fence (T43-4's other half): a
/// non-team computer's lease row whose fence starts above
/// the run's fence and the bot's last run fence, so a
/// still-open screen session from an earlier run reads
/// as stale. Busy when the computer is a team one (the
/// execution lease owns those) or another run holds it.
pub async fn acquire_dedicated_screen_lease_fence(
    pool: &PgPool,
    computer_id: &str,
    bot_id: &str,
    run_id: &str,
    owned: OwnedRun<'_>,
    now: DateTime<Utc>,
) -> Result<LeaseAcquire> {
    let expires_at = now + chrono::Duration::milliseconds(EXECUTION_LEASE_MS);
    let mut tx: Transaction<'_, Postgres> = pool.begin().await?;
    let assigned: Option<String> = sqlx::query_scalar(
        r#"SELECT b.id FROM bots b
           WHERE b.id = $1 AND b."computerSwitching" = false
             AND (b."computerId" = $2 OR EXISTS (
               SELECT 1 FROM computers m
               WHERE m.id = $2 AND m.scope = 'member' AND m."memberBotId" = b.id
                 AND b."conversationMode" = 'private'))
           FOR UPDATE OF b SKIP LOCKED"#,
    )
    .bind(bot_id)
    .bind(computer_id)
    .fetch_optional(&mut *tx)
    .await?;
    if assigned.is_none() {
        tx.rollback().await.ok();
        return Ok(LeaseAcquire::Busy);
    }
    let computer: Option<(String, String)> =
        sqlx::query_as(r#"SELECT id, scope FROM computers WHERE id = $1 FOR UPDATE SKIP LOCKED"#)
            .bind(computer_id)
            .fetch_optional(&mut *tx)
            .await?;
    match &computer {
        Some((_, scope)) if scope != "team" => {}
        _ => {
            tx.rollback().await.ok();
            return Ok(LeaseAcquire::Busy);
        }
    }
    if !lock_owned_run(&mut tx, computer_id, bot_id, run_id, owned, now).await? {
        tx.rollback().await.ok();
        return Ok(LeaseAcquire::Busy);
    }
    sqlx::query(r#"UPDATE runs SET "computerUseStartedAt" = $1 WHERE id = $2"#)
        .bind(now)
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
    let reclaimed: Option<i32> = sqlx::query_scalar(
        r#"UPDATE computer_execution_leases
           SET "runId" = $3, "expiresAt" = $4, fence = fence + 1, "updatedAt" = $5
           WHERE "computerId" = $1 AND "botId" = $2
             AND ("expiresAt" <= $6 OR "runId" = $3)
           RETURNING fence"#,
    )
    .bind(computer_id)
    .bind(bot_id)
    .bind(run_id)
    .bind(expires_at)
    .bind(now)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(fence) = reclaimed {
        tx.commit().await?;
        return Ok(LeaseAcquire::Held(ExecutionLease {
            computer_id: computer_id.to_owned(),
            bot_id: bot_id.to_owned(),
            run_id: run_id.to_owned(),
            fence: i64::from(fence),
        }));
    }
    let held: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM computer_execution_leases
           WHERE "computerId" = $1 AND "botId" = $2"#,
    )
    .bind(computer_id)
    .bind(bot_id)
    .fetch_optional(&mut *tx)
    .await?;
    if held.is_some() {
        tx.rollback().await.ok();
        return Ok(LeaseAcquire::Busy);
    }
    // Ordered and limited rather than aggregated, so
    // Postgres reads one entry of the index.
    let latest: Option<i32> = sqlx::query_scalar(
        r#"SELECT "leaseFence" FROM runs
           WHERE "botId" = $1 ORDER BY "leaseFence" DESC LIMIT 1"#,
    )
    .bind(bot_id)
    .fetch_optional(&mut *tx)
    .await?;
    let fence = i64::from(owned.fence.max(latest.unwrap_or(0))) + 1;
    let created = sqlx::query(
        r#"INSERT INTO computer_execution_leases
             (id, "computerId", "botId", "runId", fence, "expiresAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $7)"#,
    )
    .bind(crate::chat_blocks::new_id("lease"))
    .bind(computer_id)
    .bind(bot_id)
    .bind(run_id)
    .bind(fence)
    .bind(expires_at)
    .bind(now)
    .execute(&mut *tx)
    .await;
    match created {
        Ok(_) => {
            tx.commit().await?;
            Ok(LeaseAcquire::Held(ExecutionLease {
                computer_id: computer_id.to_owned(),
                bot_id: bot_id.to_owned(),
                run_id: run_id.to_owned(),
                fence,
            }))
        }
        Err(error) if is_unique(&error) => {
            tx.rollback().await.ok();
            Ok(LeaseAcquire::Busy)
        }
        Err(error) => Err(DbError::Sqlx(error)),
    }
}

async fn extend_lease(
    pool: &PgPool,
    lease: &ExecutionLease,
    now: DateTime<Utc>,
    extra_ms: i64,
) -> Result<bool> {
    let until = now + chrono::Duration::milliseconds(EXECUTION_LEASE_MS + extra_ms);
    let done = sqlx::query(
        r#"UPDATE computer_execution_leases
           SET "expiresAt" = $1, "updatedAt" = $2
           WHERE "computerId" = $3 AND "botId" = $4 AND "runId" = $5
             AND fence = $6 AND "expiresAt" > $7"#,
    )
    .bind(until)
    .bind(now)
    .bind(&lease.computer_id)
    .bind(&lease.bot_id)
    .bind(&lease.run_id)
    .bind(lease.fence)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Renew a held lease to a full period from now (T43-5);
/// answers false once the fence moved or it lapsed.
pub async fn renew_execution_lease(
    pool: &PgPool,
    lease: &ExecutionLease,
    now: DateTime<Utc>,
) -> Result<bool> {
    extend_lease(pool, lease, now, 0).await
}

/// Hold a lease for a day while its screen stays with a
/// person (T43-7).
pub async fn hold_execution_lease_for_takeover(
    pool: &PgPool,
    lease: &ExecutionLease,
    now: DateTime<Utc>,
) -> Result<bool> {
    extend_lease(pool, lease, now, 24 * 60 * 60_000 - EXECUTION_LEASE_MS).await
}

/// Expire one lease in place (TS
/// `expireComputerExecutionLeases` under the lease's
/// fence): the row stays as a tombstone so the fence
/// keeps growing, and the release signal fires.
pub async fn expire_execution_lease(
    pool: &PgPool,
    lease: &ExecutionLease,
    now: DateTime<Utc>,
) -> Result<()> {
    let epoch = DateTime::<Utc>::from_timestamp(0, 0).unwrap_or(now);
    sqlx::query(
        r#"UPDATE computer_execution_leases
           SET "expiresAt" = $1, "updatedAt" = $2
           WHERE "computerId" = $3 AND "botId" = $4 AND "runId" = $5 AND fence = $6"#,
    )
    .bind(epoch)
    .bind(now)
    .bind(&lease.computer_id)
    .bind(&lease.bot_id)
    .bind(&lease.run_id)
    .bind(lease.fence)
    .execute(pool)
    .await?;
    Ok(())
}

/// Mark a person's run as waiting for its bot's computer
/// (T43-3, T43-6): background runs of the bot yield to it.
pub async fn mark_run_waiting(
    pool: &PgPool,
    run_id: &str,
    owned: OwnedRun<'_>,
    now: DateTime<Utc>,
) -> Result<()> {
    let people: Vec<String> = rakazo_core::runs::run_state::PERSON_RUN_TRIGGERS
        .iter()
        .map(|trigger| (*trigger).to_owned())
        .collect();
    sqlx::query(
        r#"UPDATE runs SET "computerUseStartedAt" = $1
           WHERE id = $2 AND trigger = ANY($3::text[]) AND status = 'running'
             AND "leaseOwner" = $4 AND "leaseFence" = $5"#,
    )
    .bind(now)
    .bind(run_id)
    .bind(&people)
    .bind(owned.worker_id)
    .bind(owned.fence)
    .execute(pool)
    .await?;
    Ok(())
}

/// One wait look: the bot still exists, is not switching,
/// and this computer still serves it (T43-6).
pub async fn bot_computer_wait_state(
    pool: &PgPool,
    bot_id: &str,
    computer_id: &str,
) -> Result<WaitState> {
    let row: Option<(bool, bool)> = sqlx::query_as(
        r#"SELECT "computerSwitching",
           EXISTS (
             SELECT 1 FROM computers c
             WHERE c.id = $2 AND (
               EXISTS (
                 SELECT 1 FROM bots b
                 WHERE b.id = $1 AND b."computerId" = c.id AND b."archivedAt" IS NULL)
               OR EXISTS (
                 SELECT 1 FROM bots mb
                 WHERE mb.id = $1 AND mb."archivedAt" IS NULL
                   AND mb."conversationMode" = 'private'
                   AND EXISTS (
                     SELECT 1 FROM computers m
                     WHERE m.id = c.id AND m.scope = 'member'
                       AND m."memberBotId" = mb.id))))
           AS serves
           FROM bots WHERE id = $1"#,
    )
    .bind(bot_id)
    .bind(computer_id)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        Some((switching, serves)) => WaitState {
            bot_exists: true,
            switching,
            serves,
        },
        None => WaitState {
            bot_exists: false,
            switching: false,
            serves: false,
        },
    })
}
