//! Screen control leases (TOOL-32): TS
//! `apps/api/src/computers/computer-control.ts` (SQL parts) and
//! the `releaseUserControl` core in TS
//! `packages/db/src/threads/thread-takeover.ts`.
//!
//! One holder per computer: a lease id, an expiry the holder's
//! page renews by heartbeat, and the bot+person it binds. The
//! provider revoke and job scheduling live in
//! `rakazo-computers::control`; SQL lives here. Realtime notices
//! ride after the commit (the caller owns the fanout), as in
//! `reactions`.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::{PgPool, Row};

use rakazo_auth::content_rows::ContentKeyRing;

use crate::chat_blocks::append_event_with_run_in;
use crate::error::Result;
use crate::reactions::space_key;
use crate::system_tx::{Isolation, begin};

/// One computer row as the control procedures read it.
#[derive(Clone, Debug, PartialEq)]
pub struct ComputerControlRow {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
    pub kind: String,
    pub state: String,
    pub scope: String,
    pub home_key: String,
    pub provider_ref: Option<String>,
    pub running_since: Option<DateTime<Utc>>,
    pub control_holder: String,
    pub control_lease_id: Option<String>,
    pub control_lease_expires_at: Option<DateTime<Utc>>,
    pub control_bot_id: Option<String>,
    pub control_user_id: Option<String>,
    pub screen_generation: i32,
    pub screen_url: Option<String>,
    pub control_fence: i32,
    pub member_bot_id: Option<String>,
}

impl ComputerControlRow {
    /// Whether this person may act on the control (TS
    /// `holdsUserControl`): the holder is who took control, or
    /// for a lease from before holders were recorded, the person
    /// the computer is kept for.
    pub fn holds_user_control(&self, user_id: &str) -> bool {
        let holder = self.control_user_id.as_deref().unwrap_or(&self.user_id);
        holder.is_empty() || holder == user_id
    }

    /// A live user lease right now (TS `hasActiveComputerControl`).
    pub fn has_active_control(&self, now: DateTime<Utc>) -> bool {
        self.control_holder == "user"
            && self.control_lease_id.is_some()
            && self
                .control_lease_expires_at
                .is_some_and(|expires| expires > now)
    }

    /// Someone else holds a live lease (TS `anotherPersonHoldsControl`).
    pub fn another_person_holds(&self, user_id: &str, now: DateTime<Utc>) -> bool {
        self.has_active_control(now) && !self.holds_user_control(user_id)
    }

    /// This bot's screen under this person's lease (TS
    /// `holdsComputerControl`).
    pub fn holds_computer_control(&self, bot_id: &str, user_id: &str, now: DateTime<Utc>) -> bool {
        self.has_active_control(now)
            && self.control_bot_id.as_deref() == Some(bot_id)
            && self.holds_user_control(user_id)
    }

    /// The placement ref a provider call needs (TS
    /// `toComputerRef`: id is the provider ref, botId the home key).
    pub fn computer_ref(&self, _bot_id: &str) -> rakazo_adapters::computers::ComputerRef {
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
}

/// The bot and the computer a person uses with it (TS
/// `getComputerBot` + `memberComputerFor`).
#[derive(Clone, Debug, PartialEq)]
pub struct BotComputer {
    pub bot_id: String,
    pub bot_name: String,
    pub screen_generation: i32,
    /// The bot's own thread, where control events land.
    pub thread_id: Option<String>,
    pub archived_at: Option<DateTime<Utc>>,
    pub computer: Option<ComputerControlRow>,
}

const COMPUTER_COLUMNS: &str = r#"id, "spaceId", "userId", kind, state, scope, "homeKey",
    "providerRef", "runningSince", "controlHolder", "controlLeaseId",
    "controlLeaseExpiresAt", "controlBotId", "controlUserId",
    "screenGeneration", "screenUrl", "controlFence", "memberBotId""#;

fn row_to_computer(row: &sqlx::postgres::PgRow) -> Result<ComputerControlRow> {
    Ok(ComputerControlRow {
        id: row.try_get("id")?,
        space_id: row.try_get("spaceId")?,
        user_id: row.try_get("userId")?,
        kind: row.try_get("kind")?,
        state: row.try_get("state")?,
        scope: row.try_get("scope")?,
        home_key: row.try_get("homeKey")?,
        provider_ref: row.try_get("providerRef")?,
        running_since: row
            .try_get::<Option<chrono::NaiveDateTime>, _>("runningSince")?
            .map(|value| value.and_utc()),
        control_holder: row.try_get("controlHolder")?,
        control_lease_id: row.try_get("controlLeaseId")?,
        control_lease_expires_at: row
            .try_get::<Option<chrono::NaiveDateTime>, _>("controlLeaseExpiresAt")?
            .map(|value| value.and_utc()),
        control_bot_id: row.try_get("controlBotId")?,
        control_user_id: row.try_get("controlUserId")?,
        screen_generation: row.try_get("screenGeneration")?,
        screen_url: row.try_get("screenUrl")?,
        control_fence: row.try_get("controlFence")?,
        member_bot_id: row.try_get("memberBotId")?,
    })
}

/// Resolve the bot in this space and the computer this person
/// uses with it: their dedicated or member computer, else the
/// shared computer kept for the space. Mirrors the api's
/// `load_record` resolution.
pub async fn lookup_bot_computer(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
) -> Result<Option<BotComputer>> {
    let bot = sqlx::query(
        r#"SELECT name, "screenGeneration", "archivedAt" FROM bots WHERE id = $1 AND "spaceId" = $2"#,
    )
    .bind(bot_id)
    .bind(space_id)
    .fetch_optional(pool)
    .await?;
    let Some(bot) = bot else {
        return Ok(None);
    };
    let thread_id: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "botId" = $1 ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
    )
    .bind(bot_id)
    .fetch_optional(pool)
    .await?;
    let team_key = format!("team:{space_id}:{user_id}");
    let row = sqlx::query(sqlx::AssertSqlSafe(
        format!(
            r#"SELECT {COMPUTER_COLUMNS} FROM computers
           WHERE ("homeKey" = $1 AND scope = 'dedicated')
              OR "memberBotId" = $1
              OR "scopeKey" = $2
           ORDER BY CASE WHEN "homeKey" = $1 THEN 0 WHEN "memberBotId" = $1 THEN 1 ELSE 2 END,
                    "updatedAt" DESC
           LIMIT 1"#
        )
        .as_str(),
    ))
    .bind(bot_id)
    .bind(&team_key)
    .fetch_optional(pool)
    .await?;
    Ok(Some(BotComputer {
        bot_id: bot_id.to_owned(),
        bot_name: bot.try_get("name")?,
        screen_generation: bot.try_get("screenGeneration")?,
        thread_id,
        archived_at: bot.try_get("archivedAt")?,
        computer: row.as_ref().map(row_to_computer).transpose()?,
    }))
}

/// Grant a lease where control is free (TS `takeComputerControl`
/// CAS). Resolves whether the grant landed.
pub async fn grant_control(
    pool: &PgPool,
    computer_id: &str,
    bot_id: &str,
    user_id: &str,
    lease_id: &str,
    expires_at: DateTime<Utc>,
) -> Result<bool> {
    let updated = sqlx::query(
        r#"UPDATE computers
           SET "controlHolder" = 'user', "controlLeaseId" = $2,
               "controlLeaseExpiresAt" = $3, "controlBotId" = $4,
               "controlUserId" = $5, "controlFence" = "controlFence" + 1,
               "updatedAt" = now()
           WHERE id = $1 AND state = 'running' AND "maintenanceId" IS NULL
             AND "controlHolder" <> 'user' AND "controlLeaseId" IS NULL"#,
    )
    .bind(computer_id)
    .bind(lease_id)
    .bind(expires_at)
    .bind(bot_id)
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// Keep a live lease (TS `renewComputerControl`): a lapsed lease
/// is being revoked, only a live one renews.
pub async fn renew_control(
    pool: &PgPool,
    computer_id: &str,
    lease_id: &str,
    expires_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let updated = sqlx::query(
        r#"UPDATE computers SET "controlLeaseExpiresAt" = $3, "updatedAt" = now()
           WHERE id = $1 AND "controlHolder" = 'user' AND "controlLeaseId" = $2
             AND "controlLeaseExpiresAt" > $4"#,
    )
    .bind(computer_id)
    .bind(lease_id)
    .bind(expires_at)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// Clear the lease fields (TS `RELEASED_CONTROL`), optionally
/// fenced on the lease id.
async fn clear_control_fields(
    exec: &mut sqlx::PgConnection,
    computer_id: &str,
    lease_id: Option<&str>,
) -> Result<u64> {
    let updated = match lease_id {
        Some(lease_id) => {
            sqlx::query(
                r#"UPDATE computers
                   SET "controlHolder" = 'none', "controlLeaseId" = NULL,
                       "controlUserId" = NULL, "controlLeaseExpiresAt" = NULL,
                       "controlBotId" = NULL, "updatedAt" = now()
                   WHERE id = $1 AND "controlLeaseId" = $2"#,
            )
            .bind(computer_id)
            .bind(lease_id)
            .execute(exec)
            .await?
        }
        None => {
            sqlx::query(
                r#"UPDATE computers
                   SET "controlHolder" = 'none', "controlLeaseId" = NULL,
                       "controlUserId" = NULL, "controlLeaseExpiresAt" = NULL,
                       "controlBotId" = NULL, "updatedAt" = now()
                   WHERE id = $1"#,
            )
            .bind(computer_id)
            .execute(exec)
            .await?
        }
    };
    Ok(updated.rows_affected())
}

/// Roll back a grant whose expiry scheduling failed (TS
/// `takeComputerControl` catch).
pub async fn clear_control_by_lease(
    pool: &PgPool,
    computer_id: &str,
    lease_id: &str,
) -> Result<()> {
    let mut conn = pool.acquire().await?;
    clear_control_fields(&mut conn, computer_id, Some(lease_id)).await?;
    Ok(())
}

/// Draft the teaching recordings made under a lease (TS
/// `draftRecordingsOfLeaseInTransaction`, status flip; the
/// playbook build is MEM-12's). Resolves how many were drafted.
pub async fn draft_recordings_of_lease(
    exec: &mut sqlx::PgConnection,
    lease_id: &str,
) -> Result<u64> {
    let updated = sqlx::query(
        r#"UPDATE taught_skills SET status = 'draft', "updatedAt" = now()
           WHERE status = 'recording' AND recording->>'controlLeaseId' = $1"#,
    )
    .bind(lease_id)
    .execute(exec)
    .await?;
    Ok(updated.rows_affected())
}

/// A realtime notice owed after commit: `(thread_id, seq)`.
pub type ControlNotice = (String, i32);

/// End this lease in SQL (TS `releaseUserControl`): clear the
/// holder fields where the lease still matches, draft its
/// recordings, and say so in the bot's thread. Resolves the
/// notices to publish, or `None` when the lease was not held.
pub async fn release_user_control(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    computer_id: &str,
    bot_id: Option<&str>,
    lease_id: &str,
    reason: &str,
) -> Result<Option<Vec<ControlNotice>>> {
    let mut tx = begin(pool, "release computer control", Isolation::ReadCommitted).await?;
    let cleared = sqlx::query(
        r#"UPDATE computers
           SET "controlHolder" = 'none', "controlLeaseId" = NULL,
               "controlUserId" = NULL, "controlLeaseExpiresAt" = NULL,
               "controlBotId" = NULL, "updatedAt" = now()
           WHERE id = $1 AND "spaceId" = $2 AND "controlLeaseId" = $3"#,
    )
    .bind(computer_id)
    .bind(space_id)
    .bind(lease_id)
    .execute(&mut *tx)
    .await?;
    if cleared.rows_affected() != 1 {
        tx.rollback().await.ok();
        return Ok(None);
    }
    draft_recordings_of_lease(&mut tx, lease_id).await?;
    let mut notices = Vec::new();
    if let Some(bot_id) = bot_id {
        let thread_id: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM threads WHERE "botId" = $1 AND "spaceId" = $2
               ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
        )
        .bind(bot_id)
        .bind(space_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(thread_id) = thread_id {
            let key = space_key(ring, space_id);
            let seq = append_event_with_run_in(
                &mut tx,
                key.as_ref(),
                space_id,
                &thread_id,
                bot_id,
                None,
                "computer.takeover.released",
                json!({ "holder": "none", "leaseId": lease_id, "reason": reason }),
            )
            .await?;
            notices.push((thread_id, seq));
        }
    }
    tx.commit().await?;
    Ok(Some(notices))
}

/// Outcome of claiming a lapsed lease as spent (TS
/// `expireComputerControl` claim): revoke it, re-check it at its
/// new expiry, or it is already gone.
#[derive(Clone, Debug, PartialEq)]
pub enum SpentClaim {
    /// The lease is marked spent (epoch expiry); revoke input now.
    Spent,
    /// A heartbeat renewed it since the read; check again then.
    Renewed(DateTime<Utc>),
    /// The lease (or computer) is no longer there to expire.
    Gone,
}

/// Mark a lapsed lease spent so neither input nor a heartbeat
/// revives it, but keep it on the row until the provider stops
/// the person's input (TS `expireComputerControl` claim).
pub async fn claim_spent_lease(
    pool: &PgPool,
    computer_id: &str,
    lease_id: &str,
    now: DateTime<Utc>,
) -> Result<SpentClaim> {
    let claimed = sqlx::query(
        r#"UPDATE computers SET "controlLeaseExpiresAt" = '1970-01-01T00:00:00Z', "updatedAt" = now()
           WHERE id = $1 AND "controlLeaseId" = $2
             AND ("controlLeaseExpiresAt" IS NULL OR "controlLeaseExpiresAt" <= $3)"#,
    )
    .bind(computer_id)
    .bind(lease_id)
    .bind(now)
    .execute(pool)
    .await?;
    if claimed.rows_affected() == 1 {
        return Ok(SpentClaim::Spent);
    }
    let current: Option<Option<chrono::NaiveDateTime>> = sqlx::query_scalar(
        r#"SELECT "controlLeaseExpiresAt" FROM computers WHERE id = $1 AND "controlLeaseId" = $2"#,
    )
    .bind(computer_id)
    .bind(lease_id)
    .fetch_optional(pool)
    .await?;
    Ok(match current {
        Some(Some(expires)) => SpentClaim::Renewed(expires.and_utc()),
        _ => SpentClaim::Gone,
    })
}

/// Clear user control left without a lease id (TS
/// `clearInactiveUserComputerControl`).
pub async fn clear_inactive_user_control(pool: &PgPool, computer_id: &str) -> Result<bool> {
    let cleared = sqlx::query(
        r#"UPDATE computers
           SET "controlHolder" = 'none', "controlLeaseId" = NULL,
               "controlUserId" = NULL, "controlLeaseExpiresAt" = NULL,
               "controlBotId" = NULL, "updatedAt" = now()
           WHERE id = $1 AND "controlHolder" = 'user' AND "controlLeaseId" IS NULL"#,
    )
    .bind(computer_id)
    .execute(pool)
    .await?;
    Ok(cleared.rows_affected() == 1)
}

/// The run of this bot that asked a person for help on this
/// computer and still waits (TS `waitingTakeoverRun` +
/// `runsOnComputer`). Resolves `(run_id, user_id)`.
pub async fn waiting_takeover_run(
    pool: &PgPool,
    space_id: &str,
    bot_id: &str,
    computer: &ComputerControlRow,
    run_id: Option<&str>,
) -> Result<Option<(String, String)>> {
    let row = sqlx::query(
        r#"SELECT r.id, r."userId" FROM runs r
           JOIN threads t ON t.id = r."threadId"
           LEFT JOIN messages sm ON sm.id = r."sourceMessageId"
           LEFT JOIN threads smt ON smt.id = sm."threadId"
           WHERE r."spaceId" = $1 AND r."botId" = $2 AND r.status = 'waiting_takeover'
             AND ($3::text IS NULL OR r.id = $3)
             AND (
               CASE WHEN $4 = 'member' THEN (
                 $5::text IS NOT NULL AND r."botId" = $5
                 AND (t."memberUserId" = $6 OR (t."helperBotId" IS NOT NULL AND smt."memberUserId" = $6))
               ) ELSE (
                 EXISTS (SELECT 1 FROM bots b WHERE b.id = r."botId" AND b."computerId" = $7)
                 AND NOT (t."memberUserId" IS NOT NULL
                          OR (t."helperBotId" IS NOT NULL AND smt."memberUserId" IS NOT NULL))
               ) END
             )
           ORDER BY r."createdAt" DESC
           LIMIT 1"#,
    )
    .bind(space_id)
    .bind(bot_id)
    .bind(run_id)
    .bind(&computer.scope)
    .bind(&computer.member_bot_id)
    .bind(&computer.user_id)
    .bind(&computer.id)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        Some(row) => Some((row.try_get("id")?, row.try_get("userId")?)),
        None => None,
    })
}

/// A lapsed lease the sweep should end (TS per-lease expiry,
/// gathered in bulk here).
#[derive(Clone, Debug, PartialEq)]
pub struct ExpiredLease {
    pub space_id: String,
    pub computer_id: String,
    pub lease_id: String,
    pub bot_id: Option<String>,
    pub owner_user_id: String,
}

/// Leases past their expiry (or never stamped), oldest first.
pub async fn expired_control_leases(
    pool: &PgPool,
    now: DateTime<Utc>,
) -> Result<Vec<ExpiredLease>> {
    let rows = sqlx::query(
        r#"SELECT "spaceId", id, "controlLeaseId", "controlBotId", "userId"
           FROM computers
           WHERE "controlHolder" = 'user' AND "controlLeaseId" IS NOT NULL
             AND ("controlLeaseExpiresAt" IS NULL OR "controlLeaseExpiresAt" <= $1)
           ORDER BY "controlLeaseExpiresAt" ASC NULLS FIRST"#,
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(ExpiredLease {
                space_id: row.try_get("spaceId")?,
                computer_id: row.try_get("id")?,
                lease_id: row.try_get("controlLeaseId")?,
                bot_id: row.try_get("controlBotId")?,
                owner_user_id: row.try_get("userId")?,
            })
        })
        .collect::<Result<Vec<_>>>()
}

/// One computer row by id (the expiry claim's re-read).
pub async fn computer_control_row(
    pool: &PgPool,
    computer_id: &str,
) -> Result<Option<ComputerControlRow>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(
        format!(r#"SELECT {COMPUTER_COLUMNS} FROM computers WHERE id = $1"#).as_str(),
    ))
    .bind(computer_id)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(row_to_computer).transpose()
}

/// Mark a computer whose sandbox is gone stopped, fencing on
/// the provider ref (and lease when given) and skipping
/// booting/suspending rows a replacement still names (TS
/// `stoppedComputer({machine: "gone", control: "keep"})`).
/// Resolves whether the row was cleared.
pub async fn mark_computer_gone(
    pool: &PgPool,
    computer_id: &str,
    provider_ref: &str,
    lease_id: Option<&str>,
) -> Result<bool> {
    let updated = sqlx::query(
        r#"UPDATE computers
           SET state = 'stopped', "runningSince" = NULL, "providerRef" = NULL,
               "updatedAt" = now()
           WHERE id = $1 AND "providerRef" = $2
             AND state NOT IN ('booting', 'suspending')
             AND ($3::text IS NULL OR "controlLeaseId" = $3)"#,
    )
    .bind(computer_id)
    .bind(provider_ref)
    .bind(lease_id)
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// Close the run of the stretch that began at `running_since`
/// (TS `recordComputerRunEnd`). Never fails the caller: a
/// recording failure is logged, as in TS.
pub async fn record_computer_run_end(
    pool: &PgPool,
    computer_id: &str,
    running_since: Option<DateTime<Utc>>,
    reason: &str,
) {
    let ended_at = Utc::now();
    let result = if reason == "gone" {
        sqlx::query(
            r#"UPDATE computer_runs
               SET "endedAt" = COALESCE("lastSeenAt", $3), "endReason" = $4
               WHERE "computerId" = $1 AND "endedAt" IS NULL
                 AND CASE WHEN $2::timestamptz IS NULL
                      THEN "startedAt" <= $3
                      ELSE "startedAt" = $2 END"#,
        )
        .bind(computer_id)
        .bind(running_since)
        .bind(ended_at)
        .bind(reason)
        .execute(pool)
        .await
    } else {
        sqlx::query(
            r#"UPDATE computer_runs SET "endedAt" = $3, "endReason" = $4
               WHERE "computerId" = $1 AND "endedAt" IS NULL
                 AND CASE WHEN $2::timestamptz IS NULL
                      THEN "startedAt" <= $3
                      ELSE "startedAt" = $2 END"#,
        )
        .bind(computer_id)
        .bind(running_since)
        .bind(ended_at)
        .bind(reason)
        .execute(pool)
        .await
    };
    if let Err(error) = result {
        tracing::error!(
            computer_id = %computer_id,
            reason = %reason,
            "computer run record failed: {error}"
        );
    }
}
