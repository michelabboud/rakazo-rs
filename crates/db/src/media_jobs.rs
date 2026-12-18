//! Media generation jobs (PAG-16, PAG-17): the `external_effects` rows
//! that remember one generation from submission to delivery, their
//! conditional moves, the chat-recipient checks, and the follow-up
//! turn a finished video queues. TS sources:
//! `media-generation-tools.ts` (job rows, slots, saved charge),
//! `media-video-poll.ts` (poll load, recipient, wake, recovery scan),
//! `media-spend.ts` (the own-key usage row).
//!
//! Statuses and moves are TS `external-effect-status.ts` exactly:
//! submitting -> pending | polling | failed; pending -> polling |
//! failed; polling -> pending | polling | completed | failed;
//! completed and failed are final. Every conditional move compares
//! the saved `result` as jsonb and stamps `updatedAt` itself (the
//! column has no default).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use rakazo_auth::content_crypto::{ContentLocation, seal_text};
use rakazo_auth::content_rows::{ContentKeyRing, seal_mirror_prompt};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};

use crate::chat_blocks::new_id;
use crate::error::{DbError, Result};

/// The job kind on `external_effects` (TS `MEDIA_JOB_KIND`).
pub const MEDIA_JOB_KIND: &str = "media_generation_job";

pub const STATUS_SUBMITTING: &str = "media_submitting";
pub const STATUS_PENDING: &str = "media_pending";
pub const STATUS_POLLING: &str = "media_polling";
pub const STATUS_COMPLETED: &str = "media_completed";
pub const STATUS_FAILED: &str = "media_failed";

/// Where a generation is made (TS `MediaSourceRecord`): the owner's
/// own connection, or the deployment's hosted provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaJobSource {
    Connection {
        connection_id: String,
        model: String,
    },
    Hosted,
}

impl MediaJobSource {
    pub fn to_json(&self) -> Value {
        match self {
            MediaJobSource::Connection {
                connection_id,
                model,
            } => json!({
                "kind": "connection",
                "connectionId": connection_id,
                "model": model,
            }),
            MediaJobSource::Hosted => json!({ "kind": "hosted" }),
        }
    }

    /// Strict read of a saved job request's `mediaSource` (TS
    /// `readMediaJobSource`: a `readJsonColumn` reject mismatch is
    /// reported once and reads as no source).
    pub fn from_request(request: &Value) -> Option<Self> {
        let source = request.get("mediaSource")?;
        match source.get("kind").and_then(Value::as_str) {
            Some("hosted") => Some(MediaJobSource::Hosted),
            Some("connection") => {
                let connection_id = source.get("connectionId").and_then(Value::as_str)?;
                let model = source.get("model").and_then(Value::as_str)?;
                if connection_id.is_empty() || model.is_empty() {
                    return None;
                }
                Some(MediaJobSource::Connection {
                    connection_id: connection_id.to_owned(),
                    model: model.to_owned(),
                })
            }
            _ => None,
        }
    }

    pub fn is_connection(&self) -> bool {
        matches!(self, MediaJobSource::Connection { .. })
    }
}

/// The run a media job belongs to, as the generation functions take
/// it (TS `run` parameter).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaRunRef {
    pub id: String,
    pub thread_id: String,
    pub bot_id: String,
    pub user_id: String,
    pub space_id: String,
}

/// One `external_effects` media job row.
#[derive(Clone, Debug)]
pub struct MediaJob {
    pub id: String,
    pub space_id: String,
    pub run_id: String,
    pub status: String,
    pub request: Value,
    pub result: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// What a job's `result` remembers (TS `savedJob`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedJob {
    pub provider: String,
    pub job_id: Option<String>,
    pub artifact_id: Option<String>,
}

/// Strict parse of a result value (TS `savedJob.safeParse`): the
/// provider is required; ids are optional strings.
pub fn parse_saved_job(result: Option<&Value>) -> Option<SavedJob> {
    let result = result?;
    let provider = result.get("provider").and_then(Value::as_str)?;
    let job_id = match result.get("jobId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return None,
    };
    let artifact_id = match result.get("artifactId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return None,
    };
    Some(SavedJob {
        provider: provider.to_owned(),
        job_id,
        artifact_id,
    })
}

/// The hosted price a submission saved in its request (TS
/// `savedMediaCharge`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedCharge {
    pub organization_id: String,
    pub micros: i64,
}

/// Reading the saved charge: absent, present, or unreadable (TS
/// `readJsonColumn` with `reject` throws on the last, and the
/// caller stops before asking the service).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SavedChargeRead {
    Free,
    Charge(SavedCharge),
    Mismatch,
}

pub fn read_saved_charge(request: &Value) -> SavedChargeRead {
    match request.get("charge") {
        None | Some(Value::Null) => SavedChargeRead::Free,
        Some(charge) => {
            let organization_id = charge.get("organizationId").and_then(Value::as_str);
            let micros = charge.get("micros").and_then(Value::as_i64);
            match (organization_id, micros) {
                (Some(organization_id), Some(micros)) if micros > 0 => {
                    SavedChargeRead::Charge(SavedCharge {
                        organization_id: organization_id.to_owned(),
                        micros,
                    })
                }
                _ => SavedChargeRead::Mismatch,
            }
        }
    }
}

/// A job plus its run and the thread's group (the poll load, V).
#[derive(Clone, Debug)]
pub struct PollJob {
    pub job: MediaJob,
    pub run: MediaRunRef,
    pub group_id: Option<String>,
}

/// The artifact fields a message block needs.
#[derive(Clone, Debug)]
pub struct ArtifactRef {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub size: i64,
}

/// What an own-key generation cost its owner (TS `OwnKeyMediaSpend`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnKeySpend {
    pub role: &'static str,
    pub provider: String,
    pub model: String,
    pub cost_micros: Option<i64>,
    pub estimated: bool,
}

/// A stalled video job the recovery pass re-queues.
#[derive(Clone, Debug)]
pub struct StalledJob {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Why taking a submission slot failed.
#[derive(Debug)]
pub enum CreateJobError {
    Db(DbError),
    /// The idempotency key is taken; the next slot is free to try.
    SlotTaken,
}

impl From<DbError> for CreateJobError {
    fn from(error: DbError) -> Self {
        CreateJobError::Db(error)
    }
}

impl From<sqlx::Error> for CreateJobError {
    fn from(error: sqlx::Error) -> Self {
        CreateJobError::Db(DbError::from(error))
    }
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .as_deref()
        == Some("23505")
}

const JOB_COLUMNS: &str =
    r#"e.id AS id, e."spaceId" AS space_id, e."runId" AS run_id, e.status AS status,
       e.request AS request, e.result AS result, e."createdAt" AS created_at, e."updatedAt" AS updated_at"#;

fn job_from_row(row: &sqlx::postgres::PgRow) -> std::result::Result<MediaJob, sqlx::Error> {
    Ok(MediaJob {
        id: row.try_get("id")?,
        space_id: row.try_get("space_id")?,
        run_id: row.try_get("run_id")?,
        status: row.try_get("status")?,
        request: row.try_get("request")?,
        result: row.try_get("result")?,
        created_at: crate::pg_timestamp::utc_timestamp(row, "created_at")?,
        updated_at: crate::pg_timestamp::utc_timestamp(row, "updated_at")?,
    })
}

/// The media job table over one pool.
#[derive(Clone)]
pub struct MediaJobs {
    pool: PgPool,
}

impl MediaJobs {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The job this run already started for one tool call (TS: the
    /// `executionId` lookup inside the run).
    pub async fn find_prior_by_execution(
        &self,
        run_id: &str,
        execution_id: &str,
    ) -> Result<Option<MediaJob>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {JOB_COLUMNS} FROM external_effects e
             WHERE e.\"runId\" = $1 AND e.kind = $2 AND e.request ->> 'executionId' = $3
             ORDER BY e.\"createdAt\" ASC LIMIT 1"
        )))
        .bind(run_id)
        .bind(MEDIA_JOB_KIND)
        .bind(execution_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| job_from_row(&row).map_err(DbError::from))
            .transpose()
    }

    /// The job a `jobId` names, scoped to its space, user, bot and
    /// chat (TS tool-path lookup, J4).
    pub async fn find_job_for_run(
        &self,
        job_id: &str,
        space_id: &str,
        user_id: &str,
        bot_id: &str,
        thread_id: &str,
    ) -> Result<Option<MediaJob>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {JOB_COLUMNS} FROM external_effects e
             JOIN runs r ON r.id = e.\"runId\"
             WHERE e.id = $1 AND e.kind = $2 AND e.\"spaceId\" = $3
               AND r.\"userId\" = $4 AND r.\"botId\" = $5 AND r.\"threadId\" = $6"
        )))
        .bind(job_id)
        .bind(MEDIA_JOB_KIND)
        .bind(space_id)
        .bind(user_id)
        .bind(bot_id)
        .bind(thread_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| job_from_row(&row).map_err(DbError::from))
            .transpose()
    }

    /// The job a `media.poll` payload names, with its run and the
    /// thread's group (TS poll load, Q2): pending video jobs only.
    pub async fn load_poll_job(&self, job_id: &str) -> Result<Option<PollJob>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {JOB_COLUMNS},
                    r.id AS run_id_ref, r.\"threadId\" AS thread_id, r.\"botId\" AS bot_id,
                    r.\"userId\" AS user_id, r.\"spaceId\" AS run_space_id,
                    t.\"groupId\" AS group_id
             FROM external_effects e
             JOIN runs r ON r.id = e.\"runId\"
             LEFT JOIN threads t ON t.id = r.\"threadId\"
             WHERE e.id = $1 AND e.kind = $2 AND e.request ->> 'tool' = 'generate_video'
               AND e.status IN ($3, $4)"
        )))
        .bind(job_id)
        .bind(MEDIA_JOB_KIND)
        .bind(STATUS_PENDING)
        .bind(STATUS_POLLING)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let job = job_from_row(&row)?;
        Ok(Some(PollJob {
            job: MediaJob {
                run_id: row.try_get("run_id_ref")?,
                ..job
            },
            run: MediaRunRef {
                id: row.try_get("run_id_ref")?,
                thread_id: row.try_get("thread_id")?,
                bot_id: row.try_get("bot_id")?,
                user_id: row.try_get("user_id")?,
                space_id: row.try_get("run_space_id")?,
            },
            group_id: row.try_get("group_id")?,
        }))
    }

    /// Take a submission slot (TS slot loop, J7): the insert alone
    /// is the transaction; a taken key tries the next slot.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_job(
        &self,
        space_id: &str,
        run_id: &str,
        idempotency_key: &str,
        request: &Value,
        result: &Value,
    ) -> std::result::Result<MediaJob, CreateJobError> {
        let id = new_id("media");
        let row = sqlx::query(
            r#"INSERT INTO external_effects
                 (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result,
                  "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now(), now())
               RETURNING id, "spaceId" AS space_id, "runId" AS run_id, status, request, result,
                         "createdAt" AS created_at, "updatedAt" AS updated_at"#,
        )
        .bind(&id)
        .bind(space_id)
        .bind(run_id)
        .bind(MEDIA_JOB_KIND)
        .bind(idempotency_key)
        .bind(STATUS_SUBMITTING)
        .bind(request)
        .bind(result)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| {
            if is_unique_violation(&error) {
                CreateJobError::SlotTaken
            } else {
                CreateJobError::Db(DbError::from(error))
            }
        })?;
        job_from_row(&row).map_err(CreateJobError::from)
    }

    /// Free a taken slot after its confirmed price check refused
    /// (TS M5: the row is deleted so the balance stops holding it).
    pub async fn delete_job(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM external_effects WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// An image that failed stops holding its price (TS `failImage`).
    pub async fn fail_image(&self, id: &str) -> Result<()> {
        sqlx::query(
            r#"UPDATE external_effects SET status = $2, "updatedAt" = now()
               WHERE id = $1 AND status = $3"#,
        )
        .bind(id)
        .bind(STATUS_FAILED)
        .bind(STATUS_SUBMITTING)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Claim one look at a pending video, or take over a polling
    /// claim untouched since `stale_before` (TS J11). True when claimed.
    pub async fn claim_poll(&self, id: &str, stale_before: DateTime<Utc>) -> Result<bool> {
        let done = sqlx::query(
            r#"UPDATE external_effects SET status = $3, "updatedAt" = now()
               WHERE id = $1
                 AND (status = $4 OR (status = $3 AND "updatedAt" < $2))"#,
        )
        .bind(id)
        .bind(stale_before)
        .bind(STATUS_POLLING)
        .bind(STATUS_PENDING)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// Give a failed look its claim back (TS: polling -> pending).
    pub async fn release_poll(&self, id: &str) -> Result<()> {
        sqlx::query(
            r#"UPDATE external_effects SET status = $2, "updatedAt" = now()
               WHERE id = $1 AND status = $3"#,
        )
        .bind(id)
        .bind(STATUS_PENDING)
        .bind(STATUS_POLLING)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Store a video service answer under its claim (TS settle):
    /// only from `expected_status` and only while `result` still
    /// equals the saved one. True when the row moved.
    #[allow(clippy::too_many_arguments)]
    pub async fn settle_video(
        &self,
        id: &str,
        expected_status: &str,
        expected_result: &Value,
        new_status: &str,
        new_result: &Value,
    ) -> Result<bool> {
        let done = sqlx::query(
            r#"UPDATE external_effects SET status = $4, result = $5, "updatedAt" = now()
               WHERE id = $1 AND status = $2 AND result = $3"#,
        )
        .bind(id)
        .bind(expected_status)
        .bind(expected_result)
        .bind(new_status)
        .bind(new_result)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// The artifact a saved result names, in its space, for its
    /// owner and bot (TS delivery-after-attach lookup).
    pub async fn load_artifact(
        &self,
        id: &str,
        space_id: &str,
        user_id: &str,
        bot_id: &str,
    ) -> Result<Option<ArtifactRef>> {
        let row = sqlx::query(
            r#"SELECT id, name, "mimeType" AS mime_type, size
               FROM artifacts
               WHERE id = $1 AND "spaceId" = $2 AND "userId" = $3 AND "botId" = $4"#,
        )
        .bind(id)
        .bind(space_id)
        .bind(user_id)
        .bind(bot_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| {
            Ok(ArtifactRef {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
                mime_type: row.try_get("mime_type")?,
                size: row.try_get("size")?,
            })
        })
        .transpose()
    }

    /// The space a job's run belongs to (TS `mediaJob` owner lookup
    /// for the paused-space hold): `None` when the job row is gone.
    pub async fn owner_space_of_job(&self, job_id: &str) -> Result<Option<String>> {
        let space: Option<String> = sqlx::query_scalar(
            r#"SELECT r."spaceId" FROM external_effects e
               JOIN runs r ON r.id = e."runId" WHERE e.id = $1"#,
        )
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(space)
    }

    /// Whether the space is paused (TOOL-13 hold; TS `spacePaused`).
    pub async fn space_paused(&self, space_id: &str) -> Result<bool> {
        let paused: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM spaces WHERE id = $1 AND "pausedAt" IS NOT NULL)"#,
        )
        .bind(space_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(paused)
    }

    /// Video jobs no poll has touched since `updated_before`, oldest
    /// first after the cursor `(updated_at, id)` (TS recovery scan,
    /// Q11). Without a hosted video service only connection jobs
    /// progress, so the scan is narrowed to them.
    pub async fn stalled_video_jobs(
        &self,
        only_connection: bool,
        updated_before: DateTime<Utc>,
        after: Option<(DateTime<Utc>, &str)>,
        limit: i64,
    ) -> Result<Vec<StalledJob>> {
        let rows = sqlx::query(
            r#"SELECT id, "createdAt" AS created_at, "updatedAt" AS updated_at
               FROM external_effects
               WHERE kind = $1 AND request ->> 'tool' = 'generate_video'
                 AND status IN ($4, $5) AND "updatedAt" < $2
                 AND ($3 = false OR request #>> '{mediaSource,kind}' = 'connection')
                 AND ($6::timestamptz IS NULL OR ("updatedAt", id) > ($6, $7))
               ORDER BY "updatedAt" ASC, id ASC
               LIMIT $8"#,
        )
        .bind(MEDIA_JOB_KIND)
        .bind(updated_before)
        .bind(only_connection)
        .bind(STATUS_PENDING)
        .bind(STATUS_POLLING)
        .bind(after.map(|(at, _)| at))
        .bind(after.map(|(_, id)| id.to_owned()))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(StalledJob {
                    id: row.try_get("id")?,
                    created_at: crate::pg_timestamp::utc_timestamp(row, "created_at")?,
                    updated_at: crate::pg_timestamp::utc_timestamp(row, "updated_at")?,
                })
            })
            .collect()
    }
}

/// [`MediaJobs::settle_video`] inside the caller's transaction.
#[allow(clippy::too_many_arguments)]
pub async fn settle_video_in(
    tx: &mut PgConnection,
    id: &str,
    expected_status: &str,
    expected_result: &Value,
    new_status: &str,
    new_result: &Value,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE external_effects SET status = $4, result = $5, "updatedAt" = now()
           WHERE id = $1 AND status = $2 AND result = $3"#,
    )
    .bind(id)
    .bind(expected_status)
    .bind(expected_result)
    .bind(new_status)
    .bind(new_result)
    .execute(&mut *tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Give up on a job inside the caller's transaction (TS poll
/// `fail()`): pending, or polling untouched since `stale_before`,
/// becomes failed. True when the row moved.
pub async fn fail_pending_in(
    tx: &mut PgConnection,
    id: &str,
    stale_before: DateTime<Utc>,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE external_effects SET status = $3, "updatedAt" = now()
           WHERE id = $1
             AND (status = $4 OR (status = $5 AND "updatedAt" < $2))"#,
    )
    .bind(id)
    .bind(stale_before)
    .bind(STATUS_FAILED)
    .bind(STATUS_PENDING)
    .bind(STATUS_POLLING)
    .execute(&mut *tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Checkpoint a stored output on its job inside the attach
/// transaction (TS delivery `onAttached`): from submitting or
/// polling, only while `result` still equals the fetched one, the
/// job moves to polling with the artifact id added.
pub async fn checkpoint_attach_in(
    tx: &mut PgConnection,
    id: &str,
    expected_result: &Value,
    new_result: &Value,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE external_effects SET status = $4, result = $5, "updatedAt" = now()
           WHERE id = $1 AND status IN ($2, $3) AND result = $6"#,
    )
    .bind(id)
    .bind(STATUS_SUBMITTING)
    .bind(STATUS_POLLING)
    .bind(STATUS_POLLING)
    .bind(new_result)
    .bind(expected_result)
    .execute(&mut *tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Close a job completed inside the publish transaction (TS:
/// only a polling job may complete, with the provider and
/// artifact written over the result). True when the row moved.
pub async fn complete_in(
    tx: &mut PgConnection,
    id: &str,
    provider: &str,
    artifact_id: &str,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE external_effects SET status = $3, result = $4, "updatedAt" = now()
           WHERE id = $1 AND status = $2"#,
    )
    .bind(id)
    .bind(STATUS_POLLING)
    .bind(STATUS_COMPLETED)
    .bind(json!({ "provider": provider, "artifactId": artifact_id }))
    .execute(&mut *tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Close a job failed inside the caller's transaction (the silent
/// close when nobody is left to tell, Q4): pending or polling.
pub async fn close_failed_in(tx: &mut PgConnection, id: &str) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE external_effects SET status = $3, "updatedAt" = now()
           WHERE id = $1 AND status IN ($2, $4)"#,
    )
    .bind(id)
    .bind(STATUS_PENDING)
    .bind(STATUS_FAILED)
    .bind(STATUS_POLLING)
    .execute(&mut *tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Whether the chat that asked can still receive the video (TS
/// `recipientRemains`, Q4): the thread row locks first, as clearing
/// a chat does, filtered by the saved generation when there is one;
/// then the member and the unarchived bot must remain.
pub async fn recipient_remains(
    tx: &mut PgConnection,
    run: &MediaRunRef,
    thread_generation: Option<i64>,
) -> Result<bool> {
    let locked = sqlx::query(
        r#"UPDATE threads SET "nextEventSeq" = "nextEventSeq"
           WHERE id = $1 AND "spaceId" = $2
             AND ($3::bigint IS NULL OR "historyCompactionGeneration" = $3)"#,
    )
    .bind(&run.thread_id)
    .bind(&run.space_id)
    .bind(thread_generation)
    .execute(&mut *tx)
    .await?;
    if locked.rows_affected() != 1 {
        return Ok(false);
    }
    let member: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM space_members
                         WHERE "spaceId" = $1 AND "userId" = $2)"#,
    )
    .bind(&run.space_id)
    .bind(&run.user_id)
    .fetch_one(&mut *tx)
    .await?;
    if !member {
        return Ok(false);
    }
    let bot: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM bots
                         WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL)"#,
    )
    .bind(&run.bot_id)
    .bind(&run.space_id)
    .fetch_one(&mut *tx)
    .await?;
    Ok(bot)
}

/// Record what one generation on the owner's own key cost them,
/// once per job (TS `recordOwnKeyMediaSpend`): the row's `callId`
/// makes a repeat change nothing.
pub async fn record_own_key_spend(
    tx: &mut PgConnection,
    run: &MediaRunRef,
    job_id: &str,
    spend: &OwnKeySpend,
) -> Result<()> {
    let (cost_usd, cost_source): (Option<f64>, Option<&str>) = match spend.cost_micros {
        None => (None, None),
        Some(micros) => (
            Some(micros as f64 / 1_000_000.0),
            Some(if spend.estimated {
                "catalog-estimate"
            } else {
                "provider-reported"
            }),
        ),
    };
    sqlx::query(
        r#"INSERT INTO usage_records
             (id, "spaceId", "userId", "botId", "runId", "parentRunId", provider, model,
              "costUsd", "costSource", billing, "operationKind", "callId")
           VALUES ($1, $2, $3, $4, $5, $5, $6, $7, $8, $9, 'api_key', $10, $11)
           ON CONFLICT ("callId") DO NOTHING"#,
    )
    .bind(crate::billing::new_entry_id().map_err(|e| DbError::Message(e.to_string()))?)
    .bind(&run.space_id)
    .bind(&run.user_id)
    .bind(&run.bot_id)
    .bind(&run.id)
    .bind(&spend.provider)
    .bind(&spend.model)
    .bind(cost_usd)
    .bind(cost_source)
    .bind(spend.role)
    .bind(format!("media:{job_id}"))
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Queue the bot's follow-up turn for a settled video (TS
/// `queueWake`, Q7): task and run `queued`, trigger `media`, once
/// per job under the `media-wake:<job id>` nonce. Returns the run
/// id to wake after commit, or `None` when the turn already exists.
/// A paused space refuses the run insert (RKZ01) and the caller's
/// transaction rolls back (Q12).
pub async fn queue_wake(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    job_id: &str,
    run: &MediaRunRef,
    prompt: &str,
) -> Result<Option<String>> {
    let nonce = format!("media-wake:{job_id}");
    let prior: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM runs WHERE "spaceId" = $1 AND "clientNonce" = $2 LIMIT 1"#,
    )
    .bind(&run.space_id)
    .bind(&nonce)
    .fetch_optional(&mut *tx)
    .await?;
    if prior.is_some() {
        return Ok(None);
    }
    let task_id = new_id("task");
    let sealed_prompt = match crate::reactions::space_key(ring, &run.space_id) {
        Some(key) => seal_text(
            &key,
            &ContentLocation {
                table: "tasks".to_owned(),
                column: "prompt".to_owned(),
                row_id: task_id.clone(),
                owner: run.thread_id.clone(),
            },
            prompt,
        ),
        None => prompt.to_owned(),
    };
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', now(), now())"#,
    )
    .bind(&task_id)
    .bind(&run.space_id)
    .bind(&run.bot_id)
    .bind(&run.thread_id)
    .bind(&run.user_id)
    .bind(&sealed_prompt)
    .execute(&mut *tx)
    .await?;
    let run_id = new_id("run");
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
               status, trigger, "clientNonce", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', 'media', $7, now(), now())"#,
    )
    .bind(&run_id)
    .bind(&run.space_id)
    .bind(&run.bot_id)
    .bind(&run.thread_id)
    .bind(&task_id)
    .bind(&run.user_id)
    .bind(&nonce)
    .execute(&mut *tx)
    .await?;
    let sealed_mirror = match crate::reactions::space_key(ring, &run.space_id) {
        Some(key) => seal_mirror_prompt(
            &key,
            &ContentLocation {
                table: "rakazo_runs".to_owned(),
                column: "prompt".to_owned(),
                row_id: run_id.clone(),
                owner: run.thread_id.clone(),
            },
            prompt,
        ),
        None => prompt.to_owned(),
    };
    sqlx::query(
        r#"INSERT INTO public.rakazo_runs
             (run_id, bot_id, thread_id, prompt, status, status_history,
              task_id, space_id, user_id, created_at, updated_at, trigger)
           VALUES ($1, $2, $3, $4, 'queued', '["queued"]'::jsonb, $5, $6, $7, now(), now(), 'media')"#,
    )
    .bind(&run_id)
    .bind(&run.bot_id)
    .bind(&run.thread_id)
    .bind(&sealed_mirror)
    .bind(&task_id)
    .bind(&run.space_id)
    .bind(&run.user_id)
    .execute(&mut *tx)
    .await?;
    Ok(Some(run_id))
}
