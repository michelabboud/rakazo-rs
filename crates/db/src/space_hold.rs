//! MSG-11 F13: a job whose Space is paused is put back
//! for ten minutes without using an attempt (TS
//! `holdWhilePaused` in `background-job-handlers.ts`,
//! `PAUSED_SPACE_RECHECK_MS`). The queue's `hold` gives
//! the claim's attempt back under the same owner fence
//! the nack carries (`HOLD_JOB_SQL` in `queue.rs`).

use sqlx::PgPool;

use crate::error::Result;

/// The recheck delay a held job waits (10 minutes).
pub const PAUSED_SPACE_RECHECK_SECS: i64 = 10 * 60;

/// Whether the Space is paused: messaging work for it
/// waits, though replies already owed still go out (TS
/// `spacePaused`).
pub async fn space_paused(pool: &PgPool, space_id: &str) -> Result<bool> {
    let paused: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM "spaces" WHERE "id" = $1 AND "pausedAt" IS NOT NULL)"#,
    )
    .bind(space_id)
    .fetch_one(pool)
    .await?;
    Ok(paused)
}

/// The hold delay when `space_id` is paused, else None:
/// the worker hands the job back for that long without
/// using an attempt.
pub async fn paused_hold_secs(pool: &PgPool, space_id: Option<&str>) -> Result<Option<i64>> {
    match space_id {
        Some(space_id) if space_paused(pool, space_id).await? => {
            Ok(Some(PAUSED_SPACE_RECHECK_SECS))
        }
        _ => Ok(None),
    }
}
