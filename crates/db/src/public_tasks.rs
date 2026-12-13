//! Scoped public task views over the Rust worker's durable run rows.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{Executor, PgPool, Postgres, Row};

/// Shared by both binaries so either can upgrade an existing run table.
pub const CREATE_RUNS_TABLE_SQL: &str = "\
SELECT pg_advisory_xact_lock(hashtextextended('rakazo_runs_schema', 0)); \
CREATE TABLE IF NOT EXISTS public.rakazo_runs (\
  run_id text PRIMARY KEY, \
  bot_id text NOT NULL, \
  thread_id text NOT NULL, \
  prompt text NOT NULL, \
  model_provider text, \
  model_id text, \
  script jsonb, \
  status text NOT NULL, \
  status_history jsonb NOT NULL DEFAULT '[]'::jsonb, \
  fence bigint NOT NULL DEFAULT 0, \
  events jsonb NOT NULL DEFAULT '[]'::jsonb, \
  checkpoint jsonb, \
  messaging_mirrored_at timestamptz, \
  task_id text, \
  space_id text, \
  user_id text, \
  created_at timestamptz, \
  updated_at timestamptz NOT NULL DEFAULT now()\
); \
ALTER TABLE public.rakazo_runs \
  ADD COLUMN IF NOT EXISTS checkpoint jsonb, \
  ADD COLUMN IF NOT EXISTS messaging_mirrored_at timestamptz, \
  ADD COLUMN IF NOT EXISTS task_id text, \
  ADD COLUMN IF NOT EXISTS space_id text, \
  ADD COLUMN IF NOT EXISTS user_id text, \
  ADD COLUMN IF NOT EXISTS created_at timestamptz; \
CREATE INDEX IF NOT EXISTS rakazo_runs_task_id_idx ON public.rakazo_runs (task_id) \
  WHERE task_id IS NOT NULL;";

/// The index is installed atomically with the columns. An upgraded database
/// can be opened by another replica without taking the migration locks again.
pub async fn ensure_run_schema(pool: &PgPool) -> Result<(), sqlx::Error> {
    let ready: bool =
        sqlx::query_scalar("SELECT to_regclass('public.rakazo_runs_task_id_idx') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    if !ready {
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(CREATE_RUNS_TABLE_SQL)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    Ok(())
}

pub const TASK_FAILURE_MESSAGE: &str = "The bot could not finish this task";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicTaskStatus {
    Working,
    NeedsInput,
    Completed,
    Failed,
    Cancelled,
}

impl PublicTaskStatus {
    pub fn from_run_status(status: &str) -> Self {
        match status {
            "waiting_input" | "waiting_takeover" => Self::NeedsInput,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Working,
        }
    }

    /// A question settles a stream, but its task is still open for an answer.
    pub fn accepts_follow_up(self) -> bool {
        matches!(self, Self::Working | Self::NeedsInput)
    }
}

pub struct TaskSnapshot {
    pub id: String,
    pub bot_id: String,
    pub space_id: String,
    pub thread_id: String,
    pub latest_run_id: String,
    pub status: PublicTaskStatus,
    pub output: String,
    pub question: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub enum TaskRead {
    Missing,
    Paused,
    Revoked,
    Found(TaskSnapshot),
}

// A joined run id is not a public task id. Prefer the original run when it
// names the task, including legacy rows with no task metadata of their own.
const READ_TASK_SQL: &str = r#"
    WITH task_runs AS (
        SELECT run_id, bot_id, thread_id, space_id, user_id, status, events,
               COALESCE(created_at, updated_at) AS created_at, updated_at
        FROM public.rakazo_runs WHERE task_id = $1
        UNION ALL
        SELECT run_id, bot_id, thread_id, space_id, user_id, status, events,
               COALESCE(created_at, updated_at), updated_at
        FROM public.rakazo_runs WHERE run_id = $1 AND task_id IS NULL
    ), anchor AS (
        SELECT * FROM task_runs
        ORDER BY (run_id = $1) DESC, created_at, run_id LIMIT 1
    ), scope AS (
        SELECT a.*, s.id AS scoped_space_id, s."pausedAt" IS NOT NULL AS paused,
               ($3::text IS NULL OR EXISTS (
                   SELECT 1 FROM api_keys k JOIN "user" u ON u.id = k."referenceId"
                   WHERE k.id = $3 AND u.id = $2 AND u."deactivatedAt" IS NULL
                     AND COALESCE(k.enabled, true) AND (k."expiresAt" IS NULL OR k."expiresAt" > statement_timestamp())
               )) AS key_active
        FROM anchor a
        JOIN bots b ON b.id = a.bot_id
        JOIN spaces s ON s.id = COALESCE(a.space_id, b."spaceId") AND s.id = b."spaceId"
        LEFT JOIN threads t ON t.id = a.thread_id
        LEFT JOIN space_members m ON m."spaceId" = s.id AND m."userId" = $2
        WHERE s."deletingAt" IS NULL
          AND (t.id IS NULL OR t."spaceId" = s.id AND (t."memberUserId" IS NULL OR t."memberUserId" = $2))
          AND (a.user_id = $2 AND m.id IS NOT NULL
               OR a.user_id IS NULL AND (m.id IS NOT NULL OR b."userId" = $2))
    )
    SELECT r.run_id, r.bot_id, r.thread_id, a.scoped_space_id, a.paused, a.key_active,
           r.status, CASE WHEN NOT a.paused AND a.key_active THEN r.events END AS events,
           r.created_at, r.updated_at
    FROM scope a
    JOIN task_runs r ON r.bot_id = a.bot_id AND r.thread_id = a.thread_id
        AND r.user_id IS NOT DISTINCT FROM a.user_id
        AND (r.space_id = a.scoped_space_id OR r.run_id = a.run_id AND r.space_id IS NULL)
    ORDER BY r.created_at, r.run_id
"#;

/// Authorize and project from one statement snapshot. Storage errors remain
/// distinct from absence so an outage cannot look like a task transition.
pub async fn read_public_task<'e>(
    executor: impl Executor<'e, Database = Postgres>,
    task_id: &str,
    user_id: &str,
    key_id: Option<&str>,
) -> Result<TaskRead, sqlx::Error> {
    let rows = sqlx::query(READ_TASK_SQL)
        .bind(task_id)
        .bind(user_id)
        .bind(key_id)
        .fetch_all(executor)
        .await?;
    let Some(first) = rows.first() else {
        return Ok(TaskRead::Missing);
    };
    if !first.try_get::<bool, _>("key_active")? {
        return Ok(TaskRead::Revoked);
    }
    if first.try_get("paused")? {
        return Ok(TaskRead::Paused);
    }
    let latest = &rows[rows.len() - 1];
    let status = PublicTaskStatus::from_run_status(latest.try_get("status")?);
    let mut output = Vec::with_capacity(rows.len());
    let mut question = None;
    let mut updated_at = first.try_get("updated_at")?;
    for row in &rows {
        let events: Value = row.try_get("events")?;
        let events = events
            .as_array()
            .ok_or_else(|| sqlx::Error::Protocol("invalid public task event list".to_owned()))?;
        let run_status = PublicTaskStatus::from_run_status(row.try_get("status")?);
        let (text, pending_question) = project_events(events, run_status);
        if !text.is_empty() {
            output.push(text);
        }
        question = pending_question;
        updated_at = std::cmp::max(updated_at, row.try_get("updated_at")?);
    }
    Ok(TaskRead::Found(TaskSnapshot {
        id: task_id.to_owned(),
        bot_id: latest.try_get("bot_id")?,
        space_id: latest.try_get("scoped_space_id")?,
        thread_id: latest.try_get("thread_id")?,
        latest_run_id: latest.try_get("run_id")?,
        status,
        output: output.join("\n\n"),
        question: question.filter(|_| status == PublicTaskStatus::NeedsInput),
        created_at: first.try_get("created_at")?,
        updated_at,
    }))
}

fn project_events(events: &[Value], status: PublicTaskStatus) -> (String, Option<String>) {
    let mut replies = Vec::new();
    let mut reply = String::new();
    let mut question = None;
    for event in events {
        let payload = &event["payload"];
        match event["kind"].as_str() {
            Some("text") => reply.push_str(payload["text"].as_str().unwrap_or_default()),
            Some("turn") => {
                finish_reply(&mut replies, &mut reply);
                question = None;
            }
            Some("ask") => question = payload["text"].as_str().map(str::to_owned),
            Some("takeover") => {
                question = payload["reason"]
                    .as_str()
                    .or_else(|| payload["text"].as_str())
                    .map(str::to_owned);
            }
            Some("done")
                if status == PublicTaskStatus::Completed
                    && replies.is_empty()
                    && reply.trim().is_empty() =>
            {
                // Some runtimes supply the only reply in their completion event.
                reply = payload["text"].as_str().unwrap_or_default().to_owned();
            }
            _ => {}
        }
    }
    finish_reply(&mut replies, &mut reply);
    (replies.join("\n\n"), question)
}

fn finish_reply(replies: &mut Vec<String>, reply: &mut String) {
    if !reply.trim().is_empty() {
        replies.push(reply.trim().to_owned());
    }
    reply.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn output_combines_text_deltas_and_preserves_reply_boundaries() {
        let events = json!([
            {"kind": "text", "payload": {"text": "  first "}},
            {"kind": "text", "payload": {"text": "reply\n"}},
            {"kind": "ask", "payload": {"text": "earlier question"}},
            {"kind": "turn"},
            {"kind": "text", "payload": {"text": "second reply"}},
            {"kind": "takeover", "payload": {"reason": "Your turn"}},
            {"kind": "error", "payload": {"message": "synthetic provider failure"}},
        ]);
        let (output, question) =
            project_events(events.as_array().unwrap(), PublicTaskStatus::NeedsInput);
        assert_eq!(output, "first reply\n\nsecond reply");
        assert_eq!(question.as_deref(), Some("Your turn"));
    }

    #[test]
    fn terminal_reply_is_used_without_deltas() {
        let events = [json!({"kind":"done", "payload":{"text":"final reply"}})];
        let (output, _) = project_events(&events, PublicTaskStatus::Completed);
        assert_eq!(output, "final reply");
        let (output, _) = project_events(&events, PublicTaskStatus::Working);
        assert!(output.is_empty());
    }
}
