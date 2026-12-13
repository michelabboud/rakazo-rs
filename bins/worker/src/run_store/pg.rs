use rakazo_adapters::AgentRuntimeEvent;
use rakazo_contracts::ids::RunStatus;
use rakazo_core::runs::{WORKING_RUN_STATUSES, assert_transition};
use rakazo_db::ClaimedJob;
use rakazo_db::pg_row::column;
use rakazo_db::public_tasks::TASK_FAILURE_MESSAGE;
use rakazo_db::run_settlement::{
    MirrorEvent, Release, StartOutcome, append_worker_event, check_legacy_seed, lock_fenced_run,
    lock_run_thread, lock_worker_run,
};
use serde_json::Value;
use sqlx::PgPool;

use super::{
    RecordedRunEvent, RunRecord, StoreError, StoreResult, db_err, encode, event_kind, status_parse,
    status_str,
};

/// Install the run-store schema. Idempotent; called at boot on the
/// Postgres path and by gated tests.
pub async fn ensure_run_schema(pool: &PgPool) -> StoreResult<()> {
    rakazo_db::public_tasks::ensure_run_schema(pool)
        .await
        .map_err(db_err)
}

#[derive(Debug, Clone)]
pub struct PgRunStore {
    pool: PgPool,
}

impl PgRunStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn ensure_schema(&self) -> StoreResult<()> {
        ensure_run_schema(&self.pool).await
    }

    /// Insert or replace a copy-only run from `enqueue_run`.
    pub async fn create(&self, record: RunRecord) -> StoreResult<()> {
        let script = record.script.as_ref().map(encode).transpose()?;
        let history = serde_json::json!(
            record
                .status_history
                .iter()
                .map(|s| status_str(*s))
                .collect::<Vec<_>>()
        );
        let events = encode(&record.events)?;
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        check_legacy_seed(&mut tx, &record.run_id, &record.thread_id)
            .await
            .map_err(db_err)?;
        sqlx::query(
            "INSERT INTO public.rakazo_runs \
             (run_id, bot_id, thread_id, prompt, model_provider, model_id, script, status, status_history, fence, events, checkpoint) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) \
             ON CONFLICT (run_id) DO UPDATE SET \
               bot_id=EXCLUDED.bot_id, thread_id=EXCLUDED.thread_id, prompt=EXCLUDED.prompt, \
               model_provider=EXCLUDED.model_provider, model_id=EXCLUDED.model_id, script=EXCLUDED.script, \
               status=EXCLUDED.status, status_history=EXCLUDED.status_history, fence=EXCLUDED.fence, \
               events=EXCLUDED.events, checkpoint=EXCLUDED.checkpoint, updated_at=now()",
        )
        .bind(&record.run_id)
        .bind(&record.bot_id)
        .bind(&record.thread_id)
        .bind(&record.prompt)
        .bind(&record.model_provider)
        .bind(&record.model_id)
        .bind(script)
        .bind(status_str(record.status))
        .bind(&history)
        .bind(record.fence)
        .bind(events)
        .bind(&record.checkpoint)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)
    }

    pub async fn get(&self, run_id: &str) -> StoreResult<Option<RunRecord>> {
        let row = sqlx::query(
            "SELECT run_id, bot_id, thread_id, prompt, model_provider, model_id, script, \
                    status, status_history, fence, events, checkpoint \
             FROM public.rakazo_runs WHERE run_id = $1",
        )
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(decode_record(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn status(&self, run_id: &str) -> StoreResult<Option<RunStatus>> {
        let row = sqlx::query("SELECT status FROM public.rakazo_runs WHERE run_id = $1")
            .bind(run_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(status_parse(
                &column::<String>(&row, "status").map_err(db_err)?,
            )?)),
            None => Ok(None),
        }
    }

    pub async fn len(&self) -> StoreResult<usize> {
        let row = sqlx::query("SELECT count(*) AS n FROM public.rakazo_runs")
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(column::<i64>(&row, "n").map_err(db_err)?.max(0) as usize)
    }

    pub async fn transition(&self, run_id: &str, to: RunStatus) -> StoreResult<()> {
        let record = self
            .get(run_id)
            .await?
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_owned()))?;
        if !self.transition_fenced(run_id, to, record.fence).await? {
            return Err(StoreError::ConcurrentTransition);
        }
        Ok(())
    }

    /// Claim the exact copy observed when dispatch picked up the queue job.
    pub async fn claim_fenced(
        &self,
        run_id: &str,
        expected_fence: i64,
        worker_id: &str,
        job: Option<&ClaimedJob>,
    ) -> StoreResult<Option<i64>> {
        Ok(
            match self.start(run_id, expected_fence, worker_id, job).await? {
                StartOutcome::Started(fence) => Some(fence),
                _ => None,
            },
        )
    }

    pub(crate) async fn start(
        &self,
        run_id: &str,
        expected_fence: i64,
        worker_id: &str,
        job: Option<&ClaimedJob>,
    ) -> StoreResult<StartOutcome> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        lock_run_thread(&mut tx, run_id).await.map_err(db_err)?;
        let Some(run) = lock_fenced_run(&mut tx, run_id, expected_fence)
            .await
            .map_err(db_err)?
        else {
            tx.commit().await.map_err(db_err)?;
            return Ok(StartOutcome::Unavailable);
        };
        if !WORKING_RUN_STATUSES.contains(&run.status().map_err(db_err)?) {
            return Ok(StartOutcome::Unavailable);
        }
        let fence = run.start(&mut tx, worker_id, job).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(fence)
    }

    pub async fn record_event(&self, run_id: &str, event: &AgentRuntimeEvent) -> StoreResult<()> {
        let payload = encode(event)?;
        self.record_raw(run_id, event_kind(event), payload).await
    }

    pub async fn record_error(&self, run_id: &str, message: &str) -> StoreResult<()> {
        self.record_raw(
            run_id,
            "error",
            serde_json::json!({"type": "error", "message": message}),
        )
        .await
    }

    async fn record_raw(
        &self,
        run_id: &str,
        kind: &'static str,
        payload: Value,
    ) -> StoreResult<()> {
        let fence = sqlx::query_scalar("SELECT fence FROM public.rakazo_runs WHERE run_id = $1")
            .bind(run_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_owned()))?;
        if !self.record_raw_fenced(run_id, kind, payload, fence).await? {
            return Err(StoreError::ConcurrentTransition);
        }
        Ok(())
    }

    pub async fn transition_fenced(
        &self,
        run_id: &str,
        to: RunStatus,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        let release = match to {
            RunStatus::Queued => Release::Queued,
            RunStatus::WaitingInput => Release::WaitingInput { checkpoint: None },
            RunStatus::WaitingTakeover => Release::WaitingTakeover,
            RunStatus::Completed => Release::Completed {
                first_response: false,
            },
            RunStatus::Failed => Release::Failed {
                message: TASK_FAILURE_MESSAGE,
            },
            RunStatus::Cancelled => Release::Cancelled,
            RunStatus::Leased | RunStatus::Running => {
                let mut tx = self.pool.begin().await.map_err(db_err)?;
                lock_run_thread(&mut tx, run_id).await.map_err(db_err)?;
                let Some(run) = lock_fenced_run(&mut tx, run_id, expected_fence)
                    .await
                    .map_err(db_err)?
                else {
                    tx.commit().await.map_err(db_err)?;
                    return Ok(false);
                };
                assert_transition(run.status().map_err(db_err)?, to)?;
                run.transition_copy_only(&mut tx, to)
                    .await
                    .map_err(db_err)?;
                tx.commit().await.map_err(db_err)?;
                return Ok(true);
            }
        };
        self.release_fenced(run_id, expected_fence, release, None)
            .await
    }

    pub async fn pause_for_approval_fenced(
        &self,
        run_id: &str,
        expected_fence: i64,
        checkpoint: Value,
    ) -> StoreResult<bool> {
        self.release_fenced(
            run_id,
            expected_fence,
            Release::WaitingInput {
                checkpoint: Some(checkpoint),
            },
            None,
        )
        .await
    }

    pub(crate) async fn complete_fenced(
        &self,
        run_id: &str,
        expected_fence: i64,
        event: &AgentRuntimeEvent,
    ) -> StoreResult<bool> {
        self.release_fenced(
            run_id,
            expected_fence,
            Release::Completed {
                first_response: false,
            },
            Some(MirrorEvent {
                kind: event_kind(event),
                payload: encode(event)?,
            }),
        )
        .await
    }

    pub(crate) async fn retry_setup_fenced(
        &self,
        run_id: &str,
        expected_fence: i64,
        delay_secs: i64,
    ) -> StoreResult<Option<bool>> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        lock_run_thread(&mut tx, run_id).await.map_err(db_err)?;
        let Some(run) = lock_worker_run(&mut tx, run_id, expected_fence)
            .await
            .map_err(db_err)?
        else {
            tx.commit().await.map_err(db_err)?;
            return Ok(Some(false));
        };
        if !run.has_canonical() {
            return Ok(None);
        }
        assert_transition(run.status().map_err(db_err)?, RunStatus::Queued)?;
        run.release(&mut tx, Release::SetupRetry { delay_secs }, None)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(true))
    }

    async fn release_fenced(
        &self,
        run_id: &str,
        expected_fence: i64,
        release: Release<'_>,
        event: Option<MirrorEvent>,
    ) -> StoreResult<bool> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        lock_run_thread(&mut tx, run_id).await.map_err(db_err)?;
        let Some(run) = lock_worker_run(&mut tx, run_id, expected_fence)
            .await
            .map_err(db_err)?
        else {
            tx.commit().await.map_err(db_err)?;
            return Ok(false);
        };
        assert_transition(run.status().map_err(db_err)?, release.status())?;
        run.release(&mut tx, release, event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(true)
    }

    pub async fn record_event_fenced(
        &self,
        run_id: &str,
        event: &AgentRuntimeEvent,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        let payload = encode(event)?;
        self.record_raw_fenced(run_id, event_kind(event), payload, expected_fence)
            .await
    }

    pub async fn record_error_fenced(
        &self,
        run_id: &str,
        message: &str,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        self.record_raw_fenced(
            run_id,
            "error",
            serde_json::json!({"type": "error", "message": message}),
            expected_fence,
        )
        .await
    }

    async fn record_raw_fenced(
        &self,
        run_id: &str,
        kind: &'static str,
        payload: Value,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let appended = append_worker_event(
            &mut tx,
            run_id,
            expected_fence,
            MirrorEvent { kind, payload },
        )
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        if !appended && self.status(run_id).await?.is_none() {
            return Err(StoreError::UnknownRun(run_id.to_owned()));
        }
        Ok(appended)
    }

    pub async fn touch_fenced(&self, run_id: &str, expected_fence: i64) -> StoreResult<bool> {
        self.touch(run_id, expected_fence, None).await
    }

    /// Heartbeats take the copy and canonical run locks without a thread lock.
    pub(crate) async fn touch(
        &self,
        run_id: &str,
        expected_fence: i64,
        job: Option<&ClaimedJob>,
    ) -> StoreResult<bool> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let touched = match lock_worker_run(&mut tx, run_id, expected_fence)
            .await
            .map_err(db_err)?
        {
            Some(run) => run.heartbeat(&mut tx, job).await.map_err(db_err)?,
            None => false,
        };
        tx.commit().await.map_err(db_err)?;
        Ok(touched)
    }

    pub async fn bump_fence(&self, run_id: &str, expected_fence: i64) -> StoreResult<Option<i64>> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        lock_run_thread(&mut tx, run_id).await.map_err(db_err)?;
        let fence = match lock_worker_run(&mut tx, run_id, expected_fence)
            .await
            .map_err(db_err)?
        {
            Some(run) => run.reclaim(&mut tx).await.map_err(db_err)?,
            None => None,
        };
        tx.commit().await.map_err(db_err)?;
        Ok(fence)
    }
}

fn decode_status_history(value: Value) -> StoreResult<Vec<RunStatus>> {
    let fields: Vec<String> = serde_json::from_value(value)
        .map_err(|_| StoreError::Db("invalid stored run status history".to_owned()))?;
    fields.iter().map(|text| status_parse(text)).collect()
}

fn decode_record(row: &sqlx::postgres::PgRow) -> StoreResult<RunRecord> {
    let script = column::<Option<Value>>(row, "script")
        .map_err(db_err)?
        .filter(|value| !value.is_null())
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| StoreError::Db("invalid stored run script".to_owned()))?;
    let status_history = decode_status_history(column(row, "status_history").map_err(db_err)?)?;
    let events: Vec<RecordedEventRow> =
        serde_json::from_value(column(row, "events").map_err(db_err)?)
            .map_err(|_| StoreError::Db("invalid stored run events".to_owned()))?;
    Ok(RunRecord {
        run_id: column(row, "run_id").map_err(db_err)?,
        bot_id: column(row, "bot_id").map_err(db_err)?,
        thread_id: column(row, "thread_id").map_err(db_err)?,
        prompt: column(row, "prompt").map_err(db_err)?,
        model_provider: column(row, "model_provider").map_err(db_err)?,
        model_id: column(row, "model_id").map_err(db_err)?,
        script,
        status: status_parse(&column::<String>(row, "status").map_err(db_err)?)?,
        status_history,
        fence: column(row, "fence").map_err(db_err)?,
        events: events
            .into_iter()
            .map(|e| RecordedRunEvent {
                seq: e.seq,
                kind: e.kind,
                payload: e.payload,
            })
            .collect(),
        checkpoint: column(row, "checkpoint").map_err(db_err)?,
    })
}

/// Serde shape of one `events` jsonb element (see `RecordedRunEvent`).
#[derive(serde::Deserialize)]
struct RecordedEventRow {
    seq: u64,
    kind: String,
    payload: Value,
}

impl serde::Serialize for RecordedRunEvent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("seq", &self.seq)?;
        map.serialize_entry("kind", &self.kind)?;
        map.serialize_entry("payload", &self.payload)?;
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORD_SQL: &str = "SELECT 'run'::text AS run_id, 'bot'::text AS bot_id,
        'thread'::text AS thread_id, 'prompt'::text AS prompt, NULL::text AS model_provider,
        NULL::text AS model_id, NULL::jsonb AS script, 'queued'::text AS status,
        $1::jsonb AS status_history, 0::bigint AS fence, '[]'::jsonb AS events";

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn pg_run_store_distinguishes_an_empty_checkpoint_from_unreadable_run_data() {
        let url = std::env::var("TEST_DATABASE_URL").expect("requires TEST_DATABASE_URL");
        let pool = PgPool::connect(&url).await.unwrap();
        for (history, checkpoint, valid) in [
            (
                serde_json::json!(["queued"]),
                ", NULL::jsonb AS checkpoint",
                true,
            ),
            (serde_json::json!([1]), ", NULL::jsonb AS checkpoint", false),
            (
                serde_json::json!(["queued"]),
                ", NULL::int AS checkpoint",
                false,
            ),
            (serde_json::json!(["queued"]), "", false),
        ] {
            let query = format!("{RECORD_SQL}{checkpoint}");
            let row = sqlx::query(sqlx::AssertSqlSafe(query))
                .bind(history)
                .fetch_one(&pool)
                .await
                .unwrap();
            match decode_record(&row) {
                Ok(record) if valid => assert!(record.checkpoint.is_none()),
                Err(_) if !valid => {}
                _ => panic!("unexpected run record decode result"),
            }
        }
        pool.close().await;
    }
}
