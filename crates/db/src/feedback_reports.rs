//! Feedback reports (ACC-23): the row a bot files
//! when its person asks it to report a bug or suggest
//! an improvement. TS source:
//! `run-tools-feedback.ts` (the `feedbackReport`
//! writes) over the `feedback_reports` table.

use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use sqlx::PgConnection;

use crate::error::Result;

/// One report to store. `description` is already
/// secret-redacted by the caller.
#[derive(Clone, Copy, Debug)]
pub struct NewFeedbackReport<'a> {
    pub user_id: &'a str,
    pub space_id: &'a str,
    pub bot_id: &'a str,
    pub thread_id: &'a str,
    pub run_id: &'a str,
    pub kind: &'a str,
    pub description: &'a str,
}

/// Row id in the durable-id shape (see `chat_blocks`):
/// OS-random through the session-token generator, with
/// a counter fallback that never repeats in-process.
fn new_id() -> String {
    if let Ok(token) = rakazo_auth::generate_session_token() {
        let short: String = token.chars().take(24).collect();
        return format!("feedback_{short}");
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("feedback_{nanos:x}_{n:x}")
}

/// Store one report in the caller's transaction and
/// return its id.
pub async fn insert(
    tx: &mut PgConnection,
    report: &NewFeedbackReport<'_>,
) -> Result<String> {
    let id = new_id();
    sqlx::query(
        r#"INSERT INTO feedback_reports
             (id, "userId", "spaceId", "botId", "threadId", "runId", kind, description)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"#,
    )
    .bind(&id)
    .bind(report.user_id)
    .bind(report.space_id)
    .bind(report.bot_id)
    .bind(report.thread_id)
    .bind(report.run_id)
    .bind(report.kind)
    .bind(report.description)
    .execute(&mut *tx)
    .await?;
    Ok(id)
}

/// Reports this person filed at or after `since`,
/// across every bot and space (the hourly cap input).
pub async fn count_recent(
    tx: &mut PgConnection,
    user_id: &str,
    since: DateTime<Utc>,
) -> Result<i64> {
    let count: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM feedback_reports
           WHERE "userId" = $1 AND "createdAt" >= $2"#,
    )
    .bind(user_id)
    .bind(since.naive_utc())
    .fetch_one(&mut *tx)
    .await?;
    Ok(count)
}
