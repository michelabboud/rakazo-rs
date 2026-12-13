//! Worker writes are fenced on both run representations.

use chrono::{DateTime, Utc};
use rakazo_core::runs::run_state::{RunStatus, is_terminal, status_from_name, status_name};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};

use crate::pg_timestamp::optional_utc_timestamp;
use crate::public_tasks::{RUN_ATTEMPT_RESET_EVENT, TASK_FAILURE_MESSAGE};
use crate::queue::{ClaimedJob, LEASE_SECS};
use crate::row_security::system_policies_allow;

pub mod cancellation;
mod maintenance;
mod repair;
pub use maintenance::{MaintenanceRun, lock_run_for_maintenance, maintenance_lock_busy};
pub use repair::repair_terminal_runs;

const INTERRUPTED: &str = "interrupted";
const SETUP_FAILED: &str = "setup_failed";
pub const RUN_CONTINUE_TASK: &str = "run.continue";

#[derive(sqlx::FromRow)]
struct Mirror {
    run_id: String,
    thread_id: String,
    bot_id: String,
    space_id: Option<String>,
    user_id: Option<String>,
    task_id: Option<String>,
    status: String,
    fence: i64,
    canonical_lease_fence: Option<i32>,
    settlement_mismatch: bool,
    updated_at: DateTime<Utc>,
    has_canonical_schema: bool,
}

struct Canonical {
    status: RunStatus,
    fence: i32,
    owner: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    same_scope: bool,
}

/// The copy and matching canonical row are both locked until the caller commits.
pub struct LockedRun {
    mirror: Mirror,
    canonical: Option<Canonical>,
}

pub struct MirrorEvent {
    pub kind: &'static str,
    pub payload: Value,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartOutcome {
    Started(i64),
    Unavailable,
    Deferred,
}

/// Data written when a worker releases its run lease.
pub enum Release<'a> {
    Queued,
    SetupRetry {
        delay_secs: i64,
    },
    WaitingInput {
        checkpoint: Option<Value>,
    },
    WaitingTakeover,
    Completed { first_response: bool },
    Failed { message: &'a str },
    Cancelled,
}

impl Release<'_> {
    pub fn status(&self) -> RunStatus {
        match self {
            Self::Queued | Self::SetupRetry { .. } => RunStatus::Queued,
            Self::WaitingInput { .. } => RunStatus::WaitingInput,
            Self::WaitingTakeover => RunStatus::WaitingTakeover,
            Self::Completed { .. } => RunStatus::Completed,
            Self::Failed { .. } => RunStatus::Failed,
            Self::Cancelled => RunStatus::Cancelled,
        }
    }
}

fn status(value: &str) -> Result<RunStatus, sqlx::Error> {
    status_from_name(value).ok_or_else(|| sqlx::Error::Protocol("invalid stored run status".into()))
}

fn wire_names(statuses: &[RunStatus]) -> Vec<&'static str> {
    statuses.iter().copied().map(status_name).collect()
}

async fn relation_exists(conn: &mut PgConnection, relation: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(relation)
        .fetch_one(conn)
        .await
}

/// Writers that change state lock the thread before either run row. A standalone
/// worker database and some public runs have no thread to lock.
pub async fn lock_run_thread(
    conn: &mut PgConnection,
    run_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    lock_thread(conn, run_id, false).await
}

async fn lock_thread(
    conn: &mut PgConnection,
    run_id: &str,
    skip_locked: bool,
) -> Result<Option<String>, sqlx::Error> {
    if !relation_exists(conn, "threads").await? {
        return Ok(None);
    }
    let mut query = sqlx::QueryBuilder::new(
        r#"SELECT t.id FROM public.rakazo_runs w
           JOIN threads t ON t.id = w.thread_id
             AND (w.space_id IS NULL OR w.space_id = t."spaceId")
           WHERE w.run_id = "#,
    );
    query.push_bind(run_id).push(" FOR UPDATE OF t");
    if skip_locked {
        query.push(" SKIP LOCKED");
    }
    query.build_query_scalar().fetch_optional(conn).await
}

/// Canonical creators seed identified pairs themselves. The legacy upsert
/// must never replace the copy of an existing canonical run.
pub async fn check_legacy_seed(
    conn: &mut PgConnection,
    run_id: &str,
    thread_id: &str,
) -> Result<(), sqlx::Error> {
    if !relation_exists(conn, "runs").await? {
        return Ok(());
    }
    sqlx::query("SELECT id FROM threads WHERE id = $1 FOR UPDATE")
        .bind(thread_id)
        .fetch_optional(&mut *conn)
        .await?;
    sqlx::query("SELECT run_id FROM public.rakazo_runs WHERE run_id = $1 FOR UPDATE")
        .bind(run_id)
        .fetch_optional(&mut *conn)
        .await?;
    if sqlx::query_scalar::<_, String>("SELECT id FROM runs WHERE id = $1 FOR UPDATE")
        .bind(run_id)
        .fetch_optional(&mut *conn)
        .await?
        .is_some()
    {
        return Err(sqlx::Error::Protocol(
            "cannot seed an existing canonical run from the legacy store".into(),
        ));
    }
    require_settlement_visibility(conn, &["runs"]).await
}

async fn lock_mirror(
    conn: &mut PgConnection,
    run_id: &str,
    fence: Option<i64>,
    skip_locked: bool,
) -> Result<Option<Mirror>, sqlx::Error> {
    let mut query = sqlx::QueryBuilder::new(
        r#"SELECT run_id, thread_id, bot_id, space_id, user_id, task_id, status, fence, updated_at,
                  canonical_lease_fence, settlement_mismatch,
                  to_regclass('runs') IS NOT NULL AS has_canonical_schema
           FROM public.rakazo_runs WHERE run_id = "#,
    );
    query.push_bind(run_id);
    if let Some(fence) = fence {
        query.push(" AND fence = ").push_bind(fence);
    }
    query.push(" FOR UPDATE");
    if skip_locked {
        query.push(" SKIP LOCKED");
    }
    query.build_query_as().fetch_optional(conn).await
}

async fn lock_canonical(
    conn: &mut PgConnection,
    mirror: &Mirror,
) -> Result<Option<Canonical>, sqlx::Error> {
    let canonical = read_locked_canonical(conn, mirror, false).await?;
    if canonical.as_ref().is_some_and(|run| !run.same_scope) {
        return Err(sqlx::Error::Protocol(
            "worker and canonical run scopes disagree".into(),
        ));
    }
    Ok(canonical)
}

async fn read_locked_canonical(
    conn: &mut PgConnection,
    mirror: &Mirror,
    no_wait: bool,
) -> Result<Option<Canonical>, sqlx::Error> {
    if !mirror.has_canonical_schema {
        return Ok(None);
    }
    let mut query = sqlx::QueryBuilder::new(
        r#"SELECT status, "leaseFence", "leaseOwner", "leaseExpiresAt",
                  ("threadId" = $1 AND "botId" = $2
                    AND ($3::text IS NULL OR "spaceId" = $3)
                    AND ($4::text IS NULL OR "userId" = $4)
                    AND ($5::text IS NULL OR "taskId" = $5)) IS TRUE AS same_scope
           FROM runs WHERE id = $6 FOR UPDATE"#,
    );
    if no_wait {
        query.push(" NOWAIT");
    }
    let row = query
        .build()
        .bind(&mirror.thread_id)
        .bind(&mirror.bot_id)
        .bind(&mirror.space_id)
        .bind(&mirror.user_id)
        .bind(&mirror.task_id)
        .bind(&mirror.run_id)
        .fetch_optional(conn)
        .await?;
    row.map(|row| {
        Ok(Canonical {
            status: status(row.try_get("status")?)?,
            fence: row.try_get("leaseFence")?,
            owner: row.try_get("leaseOwner")?,
            expires_at: optional_utc_timestamp(&row, "leaseExpiresAt")?,
            same_scope: row.try_get("same_scope")?,
        })
    })
    .transpose()
}

async fn require_settlement_visibility(
    conn: &mut PgConnection,
    tables: &[&str],
) -> Result<(), sqlx::Error> {
    if !system_policies_allow(conn, tables).await? {
        return Err(sqlx::Error::Protocol(
            "worker row-level security system bypass is unavailable".into(),
        ));
    }
    Ok(())
}

async fn lock_scoped_run(
    conn: &mut PgConnection,
    run_id: &str,
    fence: i64,
) -> Result<Option<LockedRun>, sqlx::Error> {
    let Some(mirror) = lock_mirror(conn, run_id, Some(fence), false).await? else {
        return Ok(None);
    };
    if mirror.settlement_mismatch {
        return Ok(None);
    }
    let canonical = lock_canonical(conn, &mirror).await?;
    if canonical.is_none() {
        if mirror.has_canonical_schema {
            require_settlement_visibility(conn, &["runs"]).await?;
        }
        if mirror.canonical_lease_fence.is_some() {
            return Ok(None);
        }
    }
    Ok(Some(LockedRun { mirror, canonical }))
}

/// Lock a copy for a new claim. A claim may also pick up a canonical outcome.
pub async fn lock_fenced_run(
    conn: &mut PgConnection,
    run_id: &str,
    fence: i64,
) -> Result<Option<LockedRun>, sqlx::Error> {
    let Some(run) = lock_scoped_run(conn, run_id, fence).await? else {
        return Ok(None);
    };
    if run.follow_canonical_result(conn).await? {
        return Ok(None);
    }
    Ok(Some(run))
}

/// Turn writes must hold the canonical generation and arrive before it expires.
pub async fn lock_worker_run(
    conn: &mut PgConnection,
    run_id: &str,
    fence: i64,
) -> Result<Option<LockedRun>, sqlx::Error> {
    let Some(run) = lock_scoped_run(conn, run_id, fence).await? else {
        return Ok(None);
    };
    if let Some(canonical) = &run.canonical {
        if !run.matches_worker_lease(conn).await? || run.follow_canonical_result(conn).await? {
            return Ok(None);
        }
        let Some(expiry) = canonical.expires_at else {
            return Ok(None);
        };
        if canonical.status != RunStatus::Running
            || canonical.owner.is_none()
            || expiry <= clock(conn).await?
        {
            return Ok(None);
        }
    }
    Ok(Some(run))
}

/// Progress and steering events use the same fence without allocating a
/// thread event or writing canonical progress.
pub async fn append_worker_event(
    conn: &mut PgConnection,
    run_id: &str,
    fence: i64,
    event: MirrorEvent,
) -> Result<bool, sqlx::Error> {
    if lock_worker_run(conn, run_id, fence).await?.is_none() {
        return Ok(false);
    }
    sqlx::query(
        r#"UPDATE public.rakazo_runs
           SET updated_at = clock_timestamp(),
               events = events || jsonb_build_array(jsonb_build_object(
                   'seq', jsonb_array_length(events), 'kind', $3::text, 'payload', $4::jsonb))
           WHERE run_id = $1 AND fence = $2"#,
    )
    .bind(run_id)
    .bind(fence)
    .bind(event.kind)
    .bind(event.payload)
    .execute(conn)
    .await?;
    Ok(true)
}

async fn clock(conn: &mut PgConnection) -> Result<DateTime<Utc>, sqlx::Error> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(conn)
        .await
}

async fn job_lease_expiry(
    conn: &mut PgConnection,
    job: &ClaimedJob,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT locked_at + make_interval(secs => $4::bigint)
         FROM public.rakazo_jobs
         WHERE id = $1 AND locked_by = $2 AND attempts = $3
           AND locked_at > clock_timestamp() - make_interval(secs => $4::bigint)
         FOR UPDATE",
    )
    .bind(job.id)
    .bind(&job.locked_by)
    .bind(job.attempts)
    .bind(LEASE_SECS)
    .fetch_optional(conn)
    .await
}

async fn defer_delivery(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    retry_at: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    // Return the attempt, as for a blocked follow-up. A detached delivery has a successor.
    let result = sqlx::query(
        "UPDATE public.rakazo_jobs
         SET locked_at = NULL, locked_by = NULL, attempts = attempts - 1,
             run_at = GREATEST(run_at, $4), updated_at = clock_timestamp()
         WHERE id = $1 AND locked_by = $2 AND attempts = $3 AND key IS NOT DISTINCT FROM $5",
    )
    .bind(job.id)
    .bind(&job.locked_by)
    .bind(job.attempts)
    .bind(retry_at)
    .bind(&job.replace_key)
    .execute(conn)
    .await?;
    Ok(result.rows_affected() == 1)
}

async fn utc_writes(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    // Prisma stores UTC in timestamp(3), while the exported schema uses timestamptz.
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(conn)
        .await?;
    Ok(())
}

impl LockedRun {
    pub fn status(&self) -> Result<RunStatus, sqlx::Error> {
        status(&self.mirror.status)
    }

    pub fn has_canonical(&self) -> bool {
        self.canonical.is_some()
    }

    pub fn matches_thread(&self, thread_id: &str, bot_id: &str) -> bool {
        self.mirror.thread_id == thread_id && self.mirror.bot_id == bot_id
    }

    async fn matches_worker_lease(&self, conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
        let Some(canonical) = &self.canonical else {
            return Ok(false);
        };
        if let Some(fence) = self.mirror.canonical_lease_fence {
            return Ok(fence == canonical.fence);
        }
        // Old in-flight copies have no fence. As for heartbeat, prove ownership with the delivery token.
        let Some(owner) = &canonical.owner else {
            return Ok(false);
        };
        if !relation_exists(conn, "public.rakazo_jobs").await? {
            return Ok(false);
        }
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM public.rakazo_jobs
             WHERE task = $1 AND payload->'runId' = to_jsonb($2::text) AND locked_by = $3)",
        )
        .bind(RUN_CONTINUE_TASK)
        .bind(&self.mirror.run_id)
        .bind(owner)
        .fetch_one(conn)
        .await
    }

    async fn follow_canonical_result(&self, conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
        let Some(canonical) = &self.canonical else {
            return Ok(false);
        };
        if !is_terminal(canonical.status) {
            return Ok(false);
        }
        if self.status()? != canonical.status {
            let now = clock(conn).await?;
            let event = match canonical.status {
                RunStatus::Cancelled => Some(cancellation::mirror_cancellation(json!({}))),
                RunStatus::Failed => Some(failure_event(TASK_FAILURE_MESSAGE)),
                _ => None,
            };
            write_mirror(conn, &self.mirror, canonical.status, now, event, None).await?;
        }
        Ok(true)
    }

    /// Claim or replace an attempt. Each claim advances the canonical lease
    /// generation once, independently of the copy's transitions.
    pub async fn start(
        mut self,
        conn: &mut PgConnection,
        owner: &str,
        job: Option<&ClaimedJob>,
    ) -> Result<StartOutcome, sqlx::Error> {
        let from = self.status()?;
        let expires_at = if let (Some(_), Some(job)) = (&self.canonical, job) {
            if owner != job.locked_by {
                return Ok(StartOutcome::Unavailable);
            }
            let Some(expires_at) = job_lease_expiry(conn, job).await? else {
                return Ok(StartOutcome::Unavailable);
            };
            Some(expires_at)
        } else {
            None
        };
        let now = clock(conn).await?;
        if expires_at.is_some_and(|expiry| expiry <= now) {
            return Ok(StartOutcome::Unavailable);
        }
        let canonical_fence = if let Some(canonical) = &self.canonical {
            if matches!(canonical.status, RunStatus::Leased | RunStatus::Running)
                && canonical.owner.as_deref() != Some(owner)
                && canonical.expires_at.is_none_or(|expiry| expiry > now)
            {
                let recheck_at = now + chrono::TimeDelta::seconds(LEASE_SECS);
                let retry_at = canonical
                    .expires_at
                    .map_or(recheck_at, |expiry| expiry.min(recheck_at));
                return Ok(match job {
                    Some(job) if defer_delivery(conn, job, retry_at).await? => {
                        StartOutcome::Deferred
                    }
                    _ => StartOutcome::Unavailable,
                });
            }
            utc_writes(conn).await?;
            finish_attempt(
                conn,
                &self.mirror.run_id,
                Some(canonical.fence),
                INTERRUPTED,
                None,
                now,
            )
            .await?;
            let fence = sqlx::query_scalar::<_, i32>(
                r#"UPDATE runs SET status = 'leased', error = NULL, "leaseOwner" = $2,
                          "leaseFence" = "leaseFence" + 1,
                          "leaseExpiresAt" = $4, checkpoint = NULL, "wakeAt" = NULL, "updatedAt" = $3
                   WHERE id = $1 RETURNING "leaseFence""#,
            )
            .bind(&self.mirror.run_id)
            .bind(owner)
            .bind(now)
            .bind(expires_at.unwrap_or(now + chrono::TimeDelta::seconds(LEASE_SECS)))
            .fetch_one(&mut *conn)
            .await?;
            Some(fence)
        } else {
            None
        };
        if from == RunStatus::Queued {
            self.mirror.fence =
                write_mirror(conn, &self.mirror, RunStatus::Leased, now, None, None).await?;
            self.mirror.status = status_name(RunStatus::Leased).to_owned();
        }
        if let Some(fence) = canonical_fence {
            sqlx::query_scalar::<_, i32>(
                r#"WITH started AS (
                       UPDATE runs SET status = 'running', "startedAt" = COALESCE("startedAt", $2),
                              "computerUseStartedAt" = NULL, "updatedAt" = $2
                       WHERE id = $1 AND status = 'leased' AND "leaseOwner" = $3 AND "leaseFence" = $4
                       RETURNING id, "leaseFence"
                   ), attempted AS (
                       INSERT INTO attempts (id, "runId", fence, status, "startedAt")
                       SELECT 'attempt_' || gen_random_uuid(), id, "leaseFence", 'running', $2 FROM started
                       RETURNING "runId", fence
                   )
                   UPDATE public.rakazo_runs w SET canonical_lease_fence = attempted.fence
                   FROM attempted WHERE w.run_id = attempted."runId" RETURNING canonical_lease_fence"#,
            )
            .bind(&self.mirror.run_id)
            .bind(now)
            .bind(owner)
            .bind(fence)
            .fetch_one(&mut *conn)
            .await?;
        }
        let event = (from == RunStatus::Running).then(|| MirrorEvent {
            kind: RUN_ATTEMPT_RESET_EVENT,
            payload: json!({}),
        });
        write_mirror(conn, &self.mirror, RunStatus::Running, now, event, None)
            .await
            .map(StartOutcome::Started)
    }

    /// The dispatch queue has renewed before this call. Locking the copy first
    /// serializes this refresh with a replacement claim and with settlement.
    pub async fn heartbeat(
        self,
        conn: &mut PgConnection,
        job: Option<&ClaimedJob>,
    ) -> Result<bool, sqlx::Error> {
        if let Some(canonical) = &self.canonical {
            if canonical.status != RunStatus::Running
                || canonical.owner.is_none()
                || canonical.expires_at.is_none()
            {
                return Ok(false);
            }
            let now = clock(conn).await?;
            let expires_at = if let Some(job) = job {
                if canonical.owner.as_deref() != Some(job.locked_by.as_str()) {
                    return Ok(false);
                }
                let Some(expires_at) = job_lease_expiry(conn, job).await? else {
                    return Ok(false);
                };
                expires_at
            } else {
                now + chrono::TimeDelta::seconds(LEASE_SECS)
            };
            utc_writes(conn).await?;
            sqlx::query(
                r#"UPDATE runs
                   SET "leaseExpiresAt" = $3, "updatedAt" = $2
                   WHERE id = $1"#,
            )
            .bind(&self.mirror.run_id)
            .bind(now)
            .bind(expires_at)
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query("UPDATE public.rakazo_runs SET updated_at = clock_timestamp() WHERE run_id = $1 AND fence = $2")
            .bind(&self.mirror.run_id)
            .bind(self.mirror.fence)
            .execute(conn)
            .await?;
        Ok(true)
    }

    pub async fn release(
        self,
        conn: &mut PgConnection,
        release: Release<'_>,
        event: Option<MirrorEvent>,
    ) -> Result<DateTime<Utc>, sqlx::Error> {
        let now = clock(conn).await?;
        let to = release.status();
        let event = event.or_else(|| match &release {
            Release::Failed { message } => Some(failure_event(message)),
            _ => None,
        });
        if let Some(canonical) = &self.canonical {
            write_canonical_release(conn, &self.mirror.run_id, canonical.fence, &release, now)
                .await?;
        }
        let checkpoint = match release {
            Release::WaitingInput { checkpoint } => checkpoint,
            _ => None,
        };
        write_mirror(conn, &self.mirror, to, now, event, checkpoint).await?;
        Ok(now)
    }

    /// Compatibility for direct store transitions of copy-only runs.
    pub async fn transition_copy_only(
        self,
        conn: &mut PgConnection,
        to: RunStatus,
    ) -> Result<(), sqlx::Error> {
        if self.has_canonical() {
            return Err(sqlx::Error::Protocol(
                "canonical run claims require a worker lease owner".into(),
            ));
        }
        let now = clock(conn).await?;
        write_mirror(conn, &self.mirror, to, now, None, None).await?;
        Ok(())
    }

    pub async fn reclaim(self, conn: &mut PgConnection) -> Result<Option<i64>, sqlx::Error> {
        if let Some(canonical) = &self.canonical {
            let owner = canonical.owner.clone().ok_or_else(|| {
                sqlx::Error::Protocol("canonical run claims require a worker lease owner".into())
            })?;
            return Ok(match self.start(conn, &owner, None).await? {
                StartOutcome::Started(fence) => Some(fence),
                _ => None,
            });
        }
        let now = clock(conn).await?;
        let event = MirrorEvent {
            kind: RUN_ATTEMPT_RESET_EVENT,
            payload: json!({}),
        };
        write_mirror(conn, &self.mirror, self.status()?, now, Some(event), None)
            .await
            .map(Some)
    }
}

async fn write_mirror(
    conn: &mut PgConnection,
    mirror: &Mirror,
    to: RunStatus,
    now: DateTime<Utc>,
    event: Option<MirrorEvent>,
    checkpoint: Option<Value>,
) -> Result<i64, sqlx::Error> {
    let (kind, payload) = event.map_or((None, None), |event| {
        (Some(event.kind), Some(event.payload))
    });
    sqlx::query_scalar(
        r#"UPDATE public.rakazo_runs
           SET status = $3, fence = fence + 1, updated_at = $4,
               status_history = CASE WHEN status = $3 THEN status_history
                                     ELSE status_history || jsonb_build_array($3::text) END,
               events = CASE WHEN $5::text IS NULL THEN events ELSE
                   events || jsonb_build_array(jsonb_build_object(
                       'seq', jsonb_array_length(events), 'kind', $5, 'payload', $6::jsonb)) END,
               checkpoint = COALESCE($7, checkpoint)
           WHERE run_id = $1 AND fence = $2 RETURNING fence"#,
    )
    .bind(&mirror.run_id)
    .bind(mirror.fence)
    .bind(status_name(to))
    .bind(now)
    .bind(kind)
    .bind(payload)
    .bind(checkpoint)
    .fetch_one(conn)
    .await
}

async fn write_canonical_release(
    conn: &mut PgConnection,
    run_id: &str,
    fence: i32,
    release: &Release<'_>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    utc_writes(conn).await?;
    let to = release.status();
    let writes_error = matches!(
        release,
        Release::Queued
            | Release::SetupRetry { .. }
            | Release::Completed { .. }
            | Release::Failed { .. }
    );
    let error = match release {
        Release::Failed { message } => Some(*message),
        _ => None,
    };
    let attempt_status = match release {
        Release::Queued => INTERRUPTED,
        Release::SetupRetry { .. } => SETUP_FAILED,
        _ => status_name(to),
    };
    let wake_delay = match release {
        Release::Queued => Some(0),
        Release::SetupRetry { delay_secs } => Some(*delay_secs),
        _ => None,
    };
    let first_response_at = matches!(
        release,
        Release::Completed {
            first_response: true
        }
    )
    .then_some(now);
    sqlx::query(
        r#"UPDATE runs
           SET status = $2, "updatedAt" = $3, "leaseOwner" = NULL, "leaseExpiresAt" = NULL,
               "error" = CASE WHEN $8 THEN $4 ELSE "error" END,
               "completedAt" = CASE WHEN $5 THEN $3 ELSE "completedAt" END,
               "wakeAt" = CASE WHEN $5 THEN "wakeAt"
                               ELSE $3::timestamptz + make_interval(secs => $6::bigint) END,
               "checkpoint" = CASE WHEN $2 = 'waiting_takeover' THEN NULL ELSE "checkpoint" END,
               "firstResponseAt" = COALESCE("firstResponseAt", $7)
           WHERE id = $1"#,
    )
    .bind(run_id)
    .bind(status_name(to))
    .bind(now)
    .bind(error)
    .bind(is_terminal(to))
    .bind(wake_delay)
    .bind(first_response_at)
    .bind(writes_error)
    .execute(&mut *conn)
    .await?;
    let attempt_fence = (to != RunStatus::Cancelled).then_some(fence);
    finish_attempt(conn, run_id, attempt_fence, attempt_status, error, now).await?;
    if is_terminal(to) {
        write_task(conn, run_id, to, now, false).await?;
    }
    Ok(())
}

async fn finish_attempt(
    conn: &mut PgConnection,
    run_id: &str,
    fence: Option<i32>,
    outcome: &str,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let writes_error = outcome == SETUP_FAILED
        || outcome == status_name(RunStatus::Completed)
        || outcome == status_name(RunStatus::Failed);
    sqlx::query(
        r#"UPDATE attempts SET status = $3, "finishedAt" = $4,
                  error = CASE WHEN $6 THEN $5 ELSE error END
           WHERE "runId" = $1 AND ($2::integer IS NULL OR fence = $2) AND status = 'running'"#,
    )
    .bind(run_id)
    .bind(fence)
    .bind(outcome)
    .bind(now)
    .bind(error)
    .bind(writes_error)
    .execute(conn)
    .await?;
    Ok(())
}

async fn write_task(
    conn: &mut PgConnection,
    run_id: &str,
    to: RunStatus,
    now: DateTime<Utc>,
    historical: bool,
) -> Result<(), sqlx::Error> {
    let update = sqlx::query(
        r#"UPDATE tasks t SET status = $2, "updatedAt" = $3 FROM runs r
           WHERE r.id = $1 AND t.id = r."taskId" AND t."spaceId" = r."spaceId"
             AND t."botId" = r."botId" AND t."threadId" = r."threadId"
             AND (NOT $4 OR NOT EXISTS (
                 SELECT FROM runs newer WHERE newer."taskId" = r."taskId"
                   AND (newer."createdAt", newer.id) > (r."createdAt", r.id)))"#,
    )
    .bind(run_id)
    .bind(status_name(to))
    .bind(now)
    .bind(historical)
    .execute(conn)
    .await?;
    if !historical && update.rows_affected() != 1 {
        return Err(sqlx::Error::Protocol(
            "run task was not available to settle".into(),
        ));
    }
    Ok(())
}

fn failure_event(message: &str) -> MirrorEvent {
    MirrorEvent {
        kind: "error",
        payload: json!({"type": "error", "message": message}),
    }
}
