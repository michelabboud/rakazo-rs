//! Scoped public task views over the Rust worker's durable run rows.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{Executor, PgPool, Postgres};

use crate::ClaimedJob;
use crate::pg_row::column;
use crate::pg_timestamp::utc_timestamp;

/// Shared by both binaries so either can upgrade an existing run table.
pub const CREATE_RUNS_TABLE_SQL: &str = "\
CREATE TABLE IF NOT EXISTS rakazo_runs (\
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
  trigger text, \
  space_id text, \
  user_id text, \
  created_at timestamptz, \
  updated_at timestamptz NOT NULL DEFAULT now()\
); \
ALTER TABLE rakazo_runs \
  ADD COLUMN IF NOT EXISTS checkpoint jsonb, \
  ADD COLUMN IF NOT EXISTS messaging_mirrored_at timestamptz, \
  ADD COLUMN IF NOT EXISTS task_id text, \
  ADD COLUMN IF NOT EXISTS trigger text, \
  ADD COLUMN IF NOT EXISTS space_id text, \
  ADD COLUMN IF NOT EXISTS user_id text, \
  ADD COLUMN IF NOT EXISTS created_at timestamptz; \
CREATE INDEX IF NOT EXISTS rakazo_runs_task_id_idx ON rakazo_runs (task_id) \
  WHERE task_id IS NOT NULL; \
CREATE INDEX IF NOT EXISTS rakazo_runs_working_idx ON rakazo_runs (run_id) \
  WHERE status IN ('queued', 'leased', 'running'); \
CREATE INDEX IF NOT EXISTS rakazo_runs_queued_conversation_idx \
  ON rakazo_runs (thread_id, bot_id, space_id, user_id) \
  WHERE status = 'queued' AND trigger IN ('user', 'reaction');";

// Extend the readiness check together with the DDL on every schema change.
const RUN_SCHEMA_READY_SQL: &str = r#"
    SELECT to_regclass(format('%I.rakazo_runs_task_id_idx', $1::text)) IS NOT NULL
       AND to_regclass(format('%I.rakazo_runs_working_idx', $1::text)) IS NOT NULL
       AND to_regclass(format('%I.rakazo_runs_queued_conversation_idx', $1::text)) IS NOT NULL
       AND NOT EXISTS (
           SELECT unnest(ARRAY['checkpoint', 'messaging_mirrored_at', 'task_id',
                               'space_id', 'user_id', 'created_at', 'trigger'])::name
           EXCEPT
           SELECT attname FROM pg_attribute
           WHERE attrelid = to_regclass(format('%I.rakazo_runs', $1::text))
             AND attnum > 0 AND NOT attisdropped
       )
"#;

/// Avoid migration locks on the normal startup path.
pub async fn ensure_run_schema(pool: &PgPool) -> Result<(), sqlx::Error> {
    ensure_run_schema_in(pool, "public").await
}

async fn ensure_run_schema_in(pool: &PgPool, schema: &str) -> Result<(), sqlx::Error> {
    if sqlx::query_scalar::<_, bool>(RUN_SCHEMA_READY_SQL)
        .bind(schema)
        .fetch_one(pool)
        .await?
    {
        return Ok(());
    }

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('rakazo_runs_schema', 0))")
        .execute(&mut *tx)
        .await?;
    if !sqlx::query_scalar::<_, bool>(RUN_SCHEMA_READY_SQL)
        .bind(schema)
        .fetch_one(&mut *tx)
        .await?
    {
        sqlx::query("SELECT set_config('search_path', quote_ident($1), true)")
            .bind(schema)
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(CREATE_RUNS_TABLE_SQL)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

pub const TASK_FAILURE_MESSAGE: &str = "The bot could not finish this task";

/// Separates reclaimed execution attempts in a run's durable event log.
pub const RUN_ATTEMPT_RESET_EVENT: &str = "attempt_reset";

const FOLLOW_UP_DELAY_SECONDS: i32 = 1;

/// Send order survives an earlier job's lease expiry or retry delay. A worker
/// that finds a predecessor still working releases the keyed job without an attempt.
pub async fn defer_public_follow_up(
    pool: &PgPool,
    job: &ClaimedJob,
    run_id: &str,
) -> Result<bool, sqlx::Error> {
    // A successor can detach the job, so inspect the key under the claim lock.
    sqlx::query_scalar(
        r#"WITH blocked AS (
               SELECT 1 FROM public.rakazo_runs r
               JOIN public.rakazo_runs p
                 ON (p.task_id = r.task_id OR (p.run_id = r.task_id AND p.task_id IS NULL))
                AND p.bot_id = r.bot_id AND p.thread_id = r.thread_id
                AND p.user_id IS NOT DISTINCT FROM r.user_id
                AND (p.space_id = r.space_id OR (p.run_id = r.task_id AND p.space_id IS NULL))
               WHERE r.run_id = $3 AND (r.trigger = 'api' OR r.trigger IS NULL)
                 AND r.task_id <> r.run_id
                 AND r.status IN ('queued', 'leased', 'running')
                 AND (COALESCE(p.created_at, p.updated_at), p.run_id)
                      < (COALESCE(r.created_at, r.updated_at), r.run_id)
                 AND p.status NOT IN ('waiting_input', 'waiting_takeover', 'completed', 'failed', 'cancelled')
           ), claim AS (
               SELECT j.id, j.key FROM public.rakazo_jobs j
               WHERE j.id = $1 AND j.locked_by = $2 AND EXISTS (SELECT FROM blocked)
               FOR UPDATE OF j
           ), removed AS (
               DELETE FROM public.rakazo_jobs j USING claim c
               WHERE j.id = c.id AND c.key IS NULL
           ), released AS (
               UPDATE public.rakazo_jobs j
               SET locked_at = NULL, locked_by = NULL, attempts = j.attempts - 1,
                   run_at = statement_timestamp() + make_interval(secs => $4::int),
                   updated_at = statement_timestamp()
               FROM claim c WHERE j.id = c.id AND c.key IS NOT NULL
           )
           SELECT EXISTS (SELECT FROM blocked)"#,
    )
    .bind(job.id)
    .bind(&job.locked_by)
    .bind(run_id)
    .bind(FOLLOW_UP_DELAY_SECONDS)
    .fetch_one(pool)
    .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicTaskStatus {
    Working,
    NeedsInput,
    Completed,
    Failed,
    Cancelled,
}

impl PublicTaskStatus {
    pub fn from_run_status(status: &str) -> Result<Self, sqlx::Error> {
        Ok(match status {
            "waiting_input" | "waiting_takeover" => Self::NeedsInput,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "queued" | "leased" | "running" => Self::Working,
            _ => return Err(sqlx::Error::Protocol("invalid public task status".to_owned())),
        })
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

/// Read grants for every viewer and project events once, when the run metadata changes.
pub struct TaskViewer<'a> {
    pub user_id: &'a str,
    pub key_id: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskAccess {
    Allowed,
    Missing,
    Paused,
    Revoked,
}

pub struct TaskPoll {
    /// One result per viewer, in request order.
    pub access: Vec<TaskAccess>,
    pub version: Option<Value>,
    pub snapshot: Option<TaskSnapshot>,
}

// A joined run id is not a public task id. Resolve the task anchor from metadata
// first. Event JSON is only needed when a viewer has access and the version changed.
const READ_TASK_SQL: &str = concat!(
    r#"
    WITH task_runs AS (
        SELECT run_id, bot_id, thread_id, space_id, user_id, status,
               COALESCE(created_at, updated_at) AS created_at, updated_at
        FROM public.rakazo_runs WHERE task_id = $1
        UNION ALL
        SELECT run_id, bot_id, thread_id, space_id, user_id, status,
               COALESCE(created_at, updated_at), updated_at
        FROM public.rakazo_runs WHERE run_id = $1 AND task_id IS NULL
    ), anchor AS (
        SELECT * FROM task_runs
        ORDER BY (run_id = $1) DESC, created_at, run_id LIMIT 1
    ), scope AS (
        SELECT a.*, s.id AS scoped_space_id, s."pausedAt" IS NOT NULL AS paused,
               b."archivedAt" IS NOT NULL AS archived
        FROM anchor a
        JOIN bots b ON b.id = a.bot_id AND b."conversationMode" = 'shared'
        JOIN spaces s ON s.id = COALESCE(a.space_id, b."spaceId") AND s.id = b."spaceId"
        JOIN threads t ON t.id = a.thread_id AND t."spaceId" = s.id
        WHERE s."deletingAt" IS NULL AND "#,
    crate::bot_chat_sql!("NULL"),
    r#"
    ), scoped_runs AS (
        SELECT r.*, a.scoped_space_id
        FROM scope a
        JOIN task_runs r ON r.bot_id = a.bot_id AND r.thread_id = a.thread_id
            AND r.user_id IS NOT DISTINCT FROM a.user_id
            AND (r.space_id = a.scoped_space_id OR r.run_id = a.run_id AND r.space_id IS NULL)
    ), task_state AS (
        SELECT status FROM scoped_runs
        ORDER BY (status NOT IN ('waiting_input', 'waiting_takeover', 'completed', 'failed', 'cancelled')) DESC,
                 created_at DESC, run_id DESC LIMIT 1
    ), stamp AS (
        SELECT jsonb_agg(jsonb_build_array(run_id, status, updated_at, created_at)
                         ORDER BY created_at, run_id) AS version
        FROM scoped_runs
    ), grants AS (
        SELECT array_agg(
            CASE
                WHEN a.run_id IS NULL
                    OR (a.user_id IS NOT NULL AND a.user_id <> v.user_id)
                    OR m.id IS NULL
                    OR (a.archived AND l.status NOT IN
                        ('waiting_input', 'waiting_takeover', 'completed', 'failed', 'cancelled'))
                THEN 'missing'
                WHEN u.id IS NULL OR u."deactivatedAt" IS NOT NULL
                  OR (v.key_id IS NOT NULL AND NOT EXISTS (
                    SELECT FROM api_keys k
                    WHERE k.id = v.key_id AND k."referenceId" = u.id
                      AND COALESCE(k.enabled, true)
                      AND (k."expiresAt" IS NULL OR k."expiresAt" > statement_timestamp())
                  )) THEN 'revoked'
                WHEN a.paused THEN 'paused'
                ELSE 'allowed'
            END ORDER BY v.ordinal
        ) AS access
        FROM unnest($2::text[], $3::text[]) WITH ORDINALITY AS v(user_id, key_id, ordinal)
        LEFT JOIN scope a ON true
        LEFT JOIN task_state l ON true
        LEFT JOIN "user" u ON u.id = v.user_id
        LEFT JOIN space_members m ON m."spaceId" = a.scoped_space_id AND m."userId" = v.user_id
    )
    SELECT g.access, s.version, l.status AS task_status, d.*
    FROM grants g CROSS JOIN stamp s
    LEFT JOIN task_state l ON true
    LEFT JOIN LATERAL (
        SELECT r.run_id, r.bot_id, r.thread_id, r.scoped_space_id,
               r.status, r.created_at, r.updated_at, e.events
        FROM scoped_runs r JOIN public.rakazo_runs e ON e.run_id = r.run_id
        WHERE 'allowed' = ANY(g.access) AND s.version IS DISTINCT FROM $4::jsonb
        OFFSET 0
    ) d ON true
    ORDER BY d.created_at, d.run_id
"#
);

/// The same scoped view serves one-time reads and shared polling. Grants and
/// any new events are read from a single PostgreSQL statement snapshot.
pub async fn poll_public_task<'e>(
    executor: impl Executor<'e, Database = Postgres>,
    task_id: &str,
    viewers: &[TaskViewer<'_>],
    version: Option<&Value>,
) -> Result<TaskPoll, sqlx::Error> {
    let users: Vec<_> = viewers.iter().map(|viewer| viewer.user_id).collect();
    let keys: Vec<_> = viewers.iter().map(|viewer| viewer.key_id).collect();
    let rows = sqlx::query(READ_TASK_SQL)
        .bind(task_id)
        .bind(users)
        .bind(keys)
        .bind(version)
        .fetch_all(executor)
        .await?;
    let first = rows.first().ok_or(sqlx::Error::RowNotFound)?;
    let access = column::<Option<Vec<String>>>(first, "access")?;
    let access = match access {
        Some(access) if access.len() == viewers.len() => access,
        None if viewers.is_empty() => Vec::new(),
        _ => return Err(sqlx::Error::Protocol("invalid public task grant count".to_owned())),
    }
        .into_iter()
        .map(|value| match value.as_str() {
            "allowed" => Ok(TaskAccess::Allowed),
            "missing" => Ok(TaskAccess::Missing),
            "paused" => Ok(TaskAccess::Paused),
            "revoked" => Ok(TaskAccess::Revoked),
            _ => Err(sqlx::Error::Protocol(
                "invalid public task grant".to_owned(),
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let snapshot = if column::<Option<&str>>(first, "run_id")?.is_some() {
        Some(project_task(task_id, &rows)?)
    } else {
        None
    };
    Ok(TaskPoll {
        access,
        version: column(first, "version")?,
        snapshot,
    })
}

/// The owner-scoped task read (TS `readPublicTask` with
/// its `{taskId, userId, spaceId}` owner): the caller's
/// own task in their space, whichever chat holds it —
/// group threads included, unlike the public-API grants.
/// None when the task is not theirs.
pub async fn read_owned_task<'e>(
    executor: impl Executor<'e, Database = Postgres>,
    task_id: &str,
    user_id: &str,
    space_id: &str,
) -> Result<Option<TaskSnapshot>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT run_id, bot_id, thread_id, space_id, status, events,
                  COALESCE(created_at, updated_at) AS created_at, updated_at
           FROM public.rakazo_runs
           WHERE task_id = $1 AND user_id = $2 AND space_id = $3
           ORDER BY COALESCE(created_at, updated_at), run_id"#,
    )
    .bind(task_id)
    .bind(user_id)
    .bind(space_id)
    .fetch_all(executor)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let settled = [
        "waiting_input",
        "waiting_takeover",
        "completed",
        "failed",
        "cancelled",
    ];
    let mut unsettled: Option<PublicTaskStatus> = None;
    let mut last: Option<PublicTaskStatus> = None;
    let mut output: Vec<String> = Vec::with_capacity(rows.len());
    let mut question = None;
    let mut updated_at = utc_timestamp(&rows[0], "updated_at")?;
    for row in &rows {
        let run_status: String = column(row, "status")?;
        let parsed = PublicTaskStatus::from_run_status(&run_status)?;
        if !settled.contains(&run_status.as_str()) {
            unsettled = Some(parsed);
        }
        last = Some(parsed);
        let events: Value = column(row, "events")?;
        let events = events
            .as_array()
            .ok_or_else(|| sqlx::Error::Protocol("invalid public task event list".to_owned()))?;
        let (text, pending_question) = project_events(events, parsed)?;
        if !text.is_empty() {
            output.push(text);
        }
        question = pending_question;
        updated_at = std::cmp::max(updated_at, utc_timestamp(row, "updated_at")?);
    }
    let latest = &rows[rows.len() - 1];
    let status = unsettled.or(last).expect("at least one run");
    Ok(Some(TaskSnapshot {
        id: task_id.to_owned(),
        bot_id: column(latest, "bot_id")?,
        space_id: column::<Option<String>>(latest, "space_id")?.unwrap_or_else(|| space_id.to_owned()),
        thread_id: column(latest, "thread_id")?,
        latest_run_id: column(latest, "run_id")?,
        status,
        output: output.join("\n\n"),
        question: question.filter(|_| status == PublicTaskStatus::NeedsInput),
        created_at: utc_timestamp(&rows[0], "created_at")?,
        updated_at,
    }))
}

pub async fn read_public_task<'e>(
    executor: impl Executor<'e, Database = Postgres>,
    task_id: &str,
    user_id: &str,
    key_id: Option<&str>,
) -> Result<TaskRead, sqlx::Error> {
    let poll = poll_public_task(executor, task_id, &[TaskViewer { user_id, key_id }], None).await?;
    match poll.access.as_slice() {
        [TaskAccess::Allowed] => poll
            .snapshot
            .map(TaskRead::Found)
            .ok_or_else(|| sqlx::Error::Protocol("missing authorized task snapshot".to_owned())),
        [TaskAccess::Missing] => Ok(TaskRead::Missing),
        [TaskAccess::Paused] => Ok(TaskRead::Paused),
        [TaskAccess::Revoked] => Ok(TaskRead::Revoked),
        _ => Err(sqlx::Error::Protocol(
            "missing public task grant".to_owned(),
        )),
    }
}

fn project_task(
    task_id: &str,
    rows: &[sqlx::postgres::PgRow],
) -> Result<TaskSnapshot, sqlx::Error> {
    let first = &rows[0];
    let latest = &rows[rows.len() - 1];
    let status = PublicTaskStatus::from_run_status(column(first, "task_status")?)?;
    let mut output = Vec::with_capacity(rows.len());
    let mut question = None;
    let created_at = utc_timestamp(first, "created_at")?;
    let mut updated_at = utc_timestamp(first, "updated_at")?;
    for row in rows {
        utc_timestamp(row, "created_at")?;
        let events: Value = column(row, "events")?;
        let events = events
            .as_array()
            .ok_or_else(|| sqlx::Error::Protocol("invalid public task event list".to_owned()))?;
        let run_status = PublicTaskStatus::from_run_status(column(row, "status")?)?;
        let (text, pending_question) = project_events(events, run_status)?;
        if !text.is_empty() {
            output.push(text);
        }
        question = pending_question;
        updated_at = std::cmp::max(updated_at, utc_timestamp(row, "updated_at")?);
    }
    Ok(TaskSnapshot {
        id: task_id.to_owned(),
        bot_id: column(latest, "bot_id")?,
        space_id: column(latest, "scoped_space_id")?,
        thread_id: column(latest, "thread_id")?,
        latest_run_id: column(latest, "run_id")?,
        status,
        output: output.join("\n\n"),
        question: question.filter(|_| status == PublicTaskStatus::NeedsInput),
        created_at,
        updated_at,
    })
}

fn project_events(
    events: &[Value],
    status: PublicTaskStatus,
) -> Result<(String, Option<String>), sqlx::Error> {
    for event in events {
        let payload = &event["payload"];
        let valid = match event["kind"].as_str() {
            Some("text" | "ask") => payload["text"].is_string(),
            Some("done") => payload["text"].is_null() || payload["text"].is_string(),
            Some("takeover") => {
                payload["reason"].is_string()
                    || (payload["reason"].is_null() && payload["text"].is_string())
            }
            Some(_) => true,
            None => false,
        };
        if !valid {
            return Err(sqlx::Error::Protocol("invalid public task event".to_owned()));
        }
    }
    let attempt_start = events.iter().enumerate().rposition(|(index, event)| {
        matches!(event["kind"].as_str(), Some(RUN_ATTEMPT_RESET_EVENT))
            || ((index + 1 != events.len() || status != PublicTaskStatus::Completed)
                && event["kind"].as_str() == Some("done")
                && event["payload"]["text"].as_str().map(str::trim) == Some("stopped"))
    });
    let events = &events[attempt_start.map_or(0, |marker| marker + 1)..];

    if status == PublicTaskStatus::Completed
        && let Some(text) = events
            .iter()
            .rfind(|event| event["kind"].as_str() == Some("done"))
            .and_then(|event| event["payload"]["text"].as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
    {
        return Ok((text.to_owned(), None));
    }

    let mut replies = Vec::new();
    let mut reply = String::new();
    let mut question = None;
    for event in events {
        let payload = &event["payload"];
        match event["kind"].as_str() {
            Some("text") => {
                let text = payload["text"].as_str().ok_or_else(|| {
                    sqlx::Error::Protocol("invalid public task text".to_owned())
                })?;
                reply.push_str(text);
            }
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
            Some("approval_pause") => question = Some("Allow this action?".to_owned()),
            _ => {}
        }
    }
    finish_reply(&mut replies, &mut reply);
    Ok((replies.join("\n\n"), question))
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
            project_events(events.as_array().unwrap(), PublicTaskStatus::NeedsInput).unwrap();
        assert_eq!(output, "first reply\n\nsecond reply");
        assert_eq!(question.as_deref(), Some("Your turn"));
    }

    #[test]
    fn terminal_reply_is_used_without_deltas() {
        let events = [json!({"kind":"done", "payload":{"text":"final reply"}})];
        let (output, _) = project_events(&events, PublicTaskStatus::Completed).unwrap();
        assert_eq!(output, "final reply");
        let (output, _) = project_events(&events, PublicTaskStatus::Working).unwrap();
        assert!(output.is_empty());
    }

    #[test]
    fn stopped_can_be_the_final_reply() {
        let events = [
            json!({"kind":"text", "payload":{"text":"discarded draft"}}),
            json!({"kind":"done", "payload":{"text":"stopped"}}),
        ];
        let (output, _) = project_events(&events, PublicTaskStatus::Completed).unwrap();
        assert!(output == "stopped");
    }

    #[test]
    fn only_the_last_completion_is_projected() {
        let events = [
            json!({"kind":"text", "payload":{"text":"draft reply"}}),
            json!({"kind":"done", "payload":{"text":"earlier reply"}}),
            json!({"kind":"done", "payload":{"text":"final reply"}}),
        ];
        let (output, _) = project_events(&events, PublicTaskStatus::Completed).unwrap();
        assert_eq!(output, "final reply");
    }

    #[test]
    fn handed_back_and_reclaimed_attempts_drop_partial_output() {
        let mut events = vec![
            json!({"kind":"text", "payload":{"text":"first attempt"}}),
            json!({"kind":"done", "payload":{"text":"stopped"}}),
        ];
        let (output, _) = project_events(&events, PublicTaskStatus::Working).unwrap();
        assert!(output.is_empty());
        events.extend([
            json!({"kind":"text", "payload":{"text":"another attempt"}}),
            json!({"kind":"attempt_reset"}),
            json!({"kind":"text", "payload":{"text":"new attempt"}}),
        ]);
        let (output, _) = project_events(&events, PublicTaskStatus::Working).unwrap();
        assert_eq!(output, "new attempt");
    }

    #[test]
    fn malformed_public_task_text_returns_an_error() {
        let events = [json!({"kind":"text", "payload":{"text":17}})];
        assert!(project_events(&events, PublicTaskStatus::Working).is_err());
    }

    #[test]
    fn approval_pause_projects_a_question() {
        let events = [json!({"kind":"approval_pause", "payload":{"tool":"example_tool"}})];
        let (_, question) = project_events(&events, PublicTaskStatus::NeedsInput).unwrap();
        assert_eq!(question.as_deref(), Some("Allow this action?"));
    }
}

#[cfg(test)]
mod pg_upgrade_tests {
    use super::*;
    use sqlx::AssertSqlSafe;

    const B28_RUNS_DDL: &str = "
        CREATE TABLE rakazo_runs (
            run_id text PRIMARY KEY, bot_id text NOT NULL, thread_id text NOT NULL,
            prompt text NOT NULL, model_provider text, model_id text, script jsonb,
            status text NOT NULL, status_history jsonb NOT NULL DEFAULT '[]',
            fence bigint NOT NULL DEFAULT 0, events jsonb NOT NULL DEFAULT '[]',
            checkpoint jsonb, messaging_mirrored_at timestamptz,
            updated_at timestamptz NOT NULL DEFAULT now()
        )";
    const C00_TASK_DDL: &str = "
        ALTER TABLE rakazo_runs ADD COLUMN task_id text, ADD COLUMN space_id text,
            ADD COLUMN user_id text, ADD COLUMN created_at timestamptz;
        CREATE INDEX rakazo_runs_task_id_idx ON rakazo_runs (task_id) WHERE task_id IS NOT NULL";

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn pg_run_schema_upgrades_b28f531_and_c00ae94() {
        let url = std::env::var("TEST_DATABASE_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
            .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
        let pool = PgPool::connect(&url)
            .await
            .expect("connect TEST_DATABASE_URL");

        for (prefix, task_columns) in [("b28", false), ("c00", true)] {
            let schema = format!(
                "run_upgrade_{prefix}_{}_{}",
                std::process::id(),
                Utc::now().timestamp_nanos_opt().expect("fixture timestamp"),
            );
            sqlx::raw_sql(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
                .execute(&pool)
                .await
                .expect("create isolated run schema");
            let case_pool = pool.clone();
            let case_schema = schema.clone();
            let result = tokio::spawn(async move {
                let pool = case_pool;
                let schema = case_schema;
                let mut tx = pool.begin().await.unwrap();
                sqlx::query("SELECT set_config('search_path', quote_ident($1), true)")
                    .bind(&schema)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                sqlx::raw_sql(B28_RUNS_DDL).execute(&mut *tx).await.unwrap();
                if task_columns {
                    sqlx::raw_sql(C00_TASK_DDL).execute(&mut *tx).await.unwrap();
                }
                sqlx::query(
                    "INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status)
                     VALUES ('old_run', 'fixture_bot', 'fixture_thread', 'fixture_input', 'queued')",
                )
                .execute(&mut *tx)
                .await
                .unwrap();
                tx.commit().await.unwrap();

                let (first, second) = tokio::join!(
                    ensure_run_schema_in(&pool, &schema),
                    ensure_run_schema_in(&pool, &schema),
                );
                first.expect("upgrade run schema");
                second.expect("concurrent upgrade is idempotent");
                let row: (Option<String>, Option<String>, String) = sqlx::query_as(AssertSqlSafe(
                    format!("SELECT task_id, trigger, status FROM {schema}.rakazo_runs"),
                ))
                .fetch_one(&pool)
                .await
                .expect("old row survived and gained the task and trigger columns");
                assert_eq!(row, (None, None, "queued".to_owned()));

                let mut tx = pool.begin().await.unwrap();
                sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('rakazo_runs_schema', 0))")
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    ensure_run_schema_in(&pool, &schema),
                )
                .await
                .expect("up-to-date schema skips the migration lock")
                .unwrap();
                tx.rollback().await.unwrap();
            })
            .await;
            sqlx::raw_sql(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
                .execute(&pool)
                .await
                .expect("remove isolated run schema");
            result.expect("verify schema upgrade");
        }
    }
}
