//! Running-time records for computers (TOOL-15): the row
//! that began at the computer's `runningSince`, closed
//! when the stretch ends. TS:
//! `packages/db/src/computers/computer-runs.ts`. Recording
//! never fails the lifecycle transition that calls it.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::error::Result;

/// How a computer run ended, as stored (TS `ComputerRunEnd`).
pub const RUN_END_STOPPED: &str = "stopped";
pub const RUN_END_IDLE: &str = "idle";
pub const RUN_END_ACTIVE_LIMIT: &str = "active_limit";
pub const RUN_END_ALLOWANCE: &str = "allowance";
pub const RUN_END_REPLACED: &str = "replaced";
pub const RUN_END_GONE: &str = "gone";
pub const RUN_END_DELETED: &str = "deleted";
pub const RUN_END_RECONCILED: &str = "reconciled";

fn log_failed(transition: &str, computer_id: &str, error: &sqlx::Error) {
    tracing::error!(
        computer_id = %computer_id,
        transition = %transition,
        "computer run record failed: {error}"
    );
}

/// Note that the stretch beginning at `running_since` was
/// just seen running, so an end noticed only later is
/// placed here rather than at the moment it was noticed.
pub async fn record_computer_run_seen(
    pool: &PgPool,
    computer_id: &str,
    running_since: Option<DateTime<Utc>>,
) {
    let Some(running_since) = running_since else {
        return;
    };
    if let Err(error) = sqlx::query(
        r#"UPDATE computer_runs SET "lastSeenAt" = now()
           WHERE "computerId" = $1 AND "startedAt" = $2 AND "endedAt" IS NULL"#,
    )
    .bind(computer_id)
    .bind(running_since)
    .execute(pool)
    .await
    {
        log_failed("seen", computer_id, &error);
    }
}

/// Record the run that began at `running_since`, closing
/// an earlier open run whose end was missed. Idempotent: a
/// reconnect within the same stretch is a no-op. Host
/// (`desktop`) computers are never recorded.
#[allow(clippy::too_many_arguments)]
pub async fn record_computer_run_start(
    pool: &PgPool,
    computer_id: &str,
    space_id: &str,
    user_id: &str,
    kind: &str,
    provider_ref: Option<&str>,
    own_connection: bool,
    running_size: Option<&str>,
    running_size_since: Option<DateTime<Utc>>,
    started_at: DateTime<Utc>,
    previous_end: &str,
) {
    if kind == "desktop" {
        return;
    }
    let result = async {
        sqlx::query(
            r#"UPDATE computer_runs
               SET "endedAt" = COALESCE("lastSeenAt", $2), "endReason" = $3
               WHERE "computerId" = $1 AND "endedAt" IS NULL AND "startedAt" < $2"#,
        )
        .bind(computer_id)
        .bind(started_at)
        .bind(previous_end)
        .execute(pool)
        .await?;
        let size = if running_size_since == Some(started_at) {
            running_size
        } else {
            None
        };
        sqlx::query(
            r#"INSERT INTO computer_runs
                 (id, "computerId", "spaceId", "userId", kind, "providerRef",
                  "ownConnection", size, "startedAt")
               VALUES (gen_random_uuid()::text, $1, $2, $3, $4, $5, $6, $7, $8)
               ON CONFLICT ("computerId", "startedAt") DO NOTHING"#,
        )
        .bind(computer_id)
        .bind(space_id)
        .bind(user_id)
        .bind(kind)
        .bind(provider_ref)
        .bind(own_connection)
        .bind(size)
        .bind(started_at)
        .execute(pool)
        .await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    if let Err(error) = result {
        log_failed("start", computer_id, &error);
    }
    record_computer_run_seen(pool, computer_id, Some(started_at)).await;
}

/// Close the run of the stretch that began at
/// `running_since`, read before the stop. A restart that
/// lands before this write opens a run with a newer start,
/// which stays open. Without a start it closes every open
/// run. Never fails the caller.
pub async fn record_computer_run_end(
    pool: &PgPool,
    computer_id: &str,
    running_since: Option<DateTime<Utc>>,
    reason: &str,
) {
    let ended_at = Utc::now();
    let result = if reason == RUN_END_GONE {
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
        log_failed("end", computer_id, &error);
    }
}

/// Repair what the lifecycle did not record: close open
/// runs whose computer row is gone, is no longer running,
/// or has begun a newer stretch, and open the run of a
/// running computer that has none.
pub async fn reconcile_computer_runs(pool: &PgPool, now: DateTime<Utc>) -> Result<()> {
    sqlx::query(
        r#"UPDATE "computer_runs" AS r
           SET "endedAt" = CASE WHEN c."id" IS NULL THEN $1
                 ELSE GREATEST(COALESCE(r."lastSeenAt", $1), r."startedAt") END,
               "endReason" = CASE WHEN c."id" IS NULL THEN 'deleted' ELSE 'reconciled' END
           FROM "computer_runs" AS o
           LEFT JOIN "computers" AS c ON c."id" = o."computerId"
           WHERE r."id" = o."id"
             AND o."endedAt" IS NULL
             AND (
               c."id" IS NULL
               OR c."state" NOT IN ('running', 'booting', 'suspending')
               OR c."runningSince" IS DISTINCT FROM o."startedAt"
             )"#,
    )
    .bind(now)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO "computer_runs" ("id", "computerId", "spaceId", "userId", "kind", "providerRef", "ownConnection", "startedAt", "lastSeenAt", "size")
           SELECT gen_random_uuid()::text, c."id", c."spaceId", c."userId", c."kind", c."providerRef", c."ownConnection", c."runningSince", c."runningSince",
             CASE WHEN c."runningSizeSince" = c."runningSince" THEN c."runningSize" END
           FROM "computers" AS c
           WHERE c."state" IN ('running', 'suspending')
             AND c."runningSince" IS NOT NULL
             AND c."kind" <> 'desktop'
             AND NOT EXISTS (
               SELECT 1 FROM "computer_runs" AS r
               WHERE r."computerId" = c."id" AND r."startedAt" = c."runningSince"
             )
           ON CONFLICT ("computerId", "startedAt") DO NOTHING"#,
    )
    .execute(pool)
    .await?;
    Ok(())
}
