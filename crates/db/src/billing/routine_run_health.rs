//! How a member's own routines ran since a start
//! (BIL-4 T7): runs, failures (cancelled included),
//! and the slowest run that ended on its own. TS root:
//! `packages/db/src/runs/routine-run-health.ts`.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::error::Result;

/// One routine's run record in the window.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutineRunHealth {
    pub routine_id: String,
    pub name: String,
    pub runs: i64,
    pub failures: i64,
    /// The longest finished run in milliseconds, or
    /// `None` when none has finished.
    pub slowest_ms: Option<f64>,
}

/// The member's own routines in one space (optionally
/// one bot), most failures first, at most `limit`.
/// `complete` is false when more than `limit` exist.
pub async fn read_routine_run_health(
    pool: &PgPool,
    user_id: &str,
    space_id: &str,
    bot_id: Option<&str>,
    since: DateTime<Utc>,
    limit: i64,
) -> Result<(Vec<RoutineRunHealth>, bool)> {
    let rows = sqlx::query(
        r#"SELECT ro.id AS "routineId", ro.name, COUNT(*)::int AS runs,
             (COUNT(*) FILTER (WHERE r.status IN ('failed', 'cancelled')))::int AS failures,
             MAX(EXTRACT(EPOCH FROM (r."completedAt" - r."startedAt")) * 1000)
               FILTER (WHERE r.status IN ('completed', 'failed'))::double precision AS "slowestMs"
           FROM runs r
           JOIN routines ro ON ro.id = r."routineId" AND ro."spaceId" = $2
             AND ro."userId" = $1
           WHERE r."spaceId" = $2 AND r."userId" = $1
             AND COALESCE(r."startedAt", r."createdAt") >= $3
             AND ($4::text IS NULL OR r."botId" = $4)
           GROUP BY ro.id, ro.name
           ORDER BY failures DESC, runs DESC, ro.id
           LIMIT $5"#,
    )
    .bind(user_id)
    .bind(space_id)
    .bind(since.naive_utc())
    .bind(bot_id)
    .bind(limit + 1)
    .fetch_all(pool)
    .await?;
    use sqlx::Row;
    let mut routines: Vec<RoutineRunHealth> = rows
        .iter()
        .map(|row| RoutineRunHealth {
            routine_id: row.get("routineId"),
            name: row.get("name"),
            runs: i64::from(row.get::<i32, _>("runs")),
            failures: i64::from(row.get::<i32, _>("failures")),
            slowest_ms: row.get("slowestMs"),
        })
        .collect();
    let complete = routines.len() as i64 <= limit;
    routines.truncate(limit.max(0) as usize);
    Ok((routines, complete))
}
