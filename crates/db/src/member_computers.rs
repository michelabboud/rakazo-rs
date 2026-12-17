//! Member computers leaving their reach (ORG-22 D8):
//! retire a bot's or a member's computers in the
//! caller's transaction — out of every lookup's reach
//! under a `retired:` scope key — each with its backup
//! cleanup job due in ten minutes. TS source:
//! `packages/db/src/computers/computers.ts`
//! (`retireMemberComputers`, `retiredComputerScopeKey`)
//! and `packages/adapters/src/computers/member-computers.ts`
//! (`memberComputerCleanupJob`).

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};

use crate::queue::{ENQUEUE_JOB_SQL, Job};

/// The cleanup job's task (TS `memberComputerCleanupJob`).
pub const CLEANUP_TASK: &str = "computer.member-cleanup";

/// The job's replace key (TS `memberComputerCleanupJobKey`).
pub fn cleanup_key(computer_id: &str) -> String {
    format!("{CLEANUP_TASK}:{computer_id}")
}

/// Whose member computers retire: one bot's, or one
/// member's in one space (ORG-6 departures).
#[derive(Clone, Copy, Debug)]
pub enum MemberComputers<'a> {
    OfBot(&'a str),
    OfMember {
        space_id: &'a str,
        user_id: &'a str,
    },
}

/// One retired computer, for its after-commit cleanup.
#[derive(Clone, Debug)]
pub struct Retired {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
}

fn cleanup_job(retired: &Retired, available_at: Option<DateTime<Utc>>) -> Job {
    Job {
        name: CLEANUP_TASK.to_owned(),
        payload: serde_json::json!({
            "spaceId": retired.space_id,
            "userId": retired.user_id,
            "computerId": retired.id,
        }),
        queue_name: None,
        available_at,
        max_attempts: Some(20),
        replace_key: Some(cleanup_key(&retired.id)),
    }
}

async fn enqueue(pool_or_tx: &mut PgConnection, job: &Job) -> Result<(), sqlx::Error> {
    sqlx::query(ENQUEUE_JOB_SQL)
        .bind(&job.name)
        .bind(&job.payload)
        .bind(&job.queue_name)
        .bind(job.available_at)
        .bind(job.max_attempts)
        .bind(&job.replace_key)
        .execute(&mut *pool_or_tx)
        .await?;
    Ok(())
}

/// Retire matching member computers in this transaction
/// (D8): the scope key stops naming them to any lookup,
/// and each records its cleanup job. The backup delay
/// lets the after-commit cleanup run first.
pub async fn retire(
    tx: &mut PgConnection,
    computers: &MemberComputers<'_>,
) -> Result<Vec<Retired>, sqlx::Error> {
    let rows = match computers {
        MemberComputers::OfBot(bot_id) => {
            sqlx::query(
                r#"SELECT id, "spaceId", "userId" FROM computers
                   WHERE scope = 'member' AND "memberBotId" = $1 ORDER BY id"#,
            )
            .bind(bot_id)
            .fetch_all(&mut *tx)
            .await?
        }
        MemberComputers::OfMember { space_id, user_id } => {
            sqlx::query(
                r#"SELECT id, "spaceId", "userId" FROM computers
                   WHERE scope = 'member' AND "spaceId" = $1 AND "userId" = $2 ORDER BY id"#,
            )
            .bind(space_id)
            .bind(user_id)
            .fetch_all(&mut *tx)
            .await?
        }
    };
    let mut retired: Vec<Retired> = Vec::with_capacity(rows.len());
    for row in &rows {
        retired.push(Retired {
            id: row.try_get("id")?,
            space_id: row.try_get("spaceId")?,
            user_id: row.try_get("userId")?,
        });
    }
    for computer in &retired {
        sqlx::query(
            r#"UPDATE computers
                SET "scopeKey" = 'retired:' || id, "memberBotId" = NULL
                WHERE id = $1"#,
        )
        .bind(&computer.id)
        .execute(&mut *tx)
        .await?;
        let job = cleanup_job(
            computer,
            Some(Utc::now() + chrono::Duration::minutes(10)),
        );
        enqueue(&mut *tx, &job).await?;
    }
    Ok(retired)
}

/// A retired computer is gone: its backup job goes too
/// (TS `jobs.cancel(memberComputerCleanupJobKey(id))`).
pub async fn forget_backup_job(pool: &PgPool, computer_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query(r#"DELETE FROM rakazo_jobs WHERE key = $1"#)
        .bind(cleanup_key(computer_id))
        .execute(pool)
        .await?;
    Ok(())
}

/// Bring a retired computer's cleanup forward to now
/// (TS `jobs.enqueue(memberComputerCleanupJob(...))`
/// after a failed immediate cleanup).
pub async fn retry_now(pool: &PgPool, retired: &Retired) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let job = cleanup_job(retired, None);
    enqueue(&mut conn, &job).await
}
