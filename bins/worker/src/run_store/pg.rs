use rakazo_adapters::AgentRuntimeEvent;
use rakazo_contracts::ids::RunStatus;
use rakazo_core::runs::{assert_transition, next_fence};
use rakazo_db::pg_row::column;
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

    // S5: rakazo_runs carries tenant RLS from migration 0010 and the
    // worker reads/writes runs across spaces with no tenant context,
    // so every operation runs in a system transaction.
    async fn begin_system(
        &self,
        reason: &'static str,
    ) -> StoreResult<sqlx::Transaction<'_, sqlx::Postgres>> {
        rakazo_db::system_tx::begin(
            &self.pool,
            reason,
            rakazo_db::system_tx::Isolation::ReadCommitted,
        )
        .await
        .map_err(db_err)
    }

    /// T5: record a terminal outcome in the canonical runs table in
    /// the same transaction (the mirror fence is already held).
    async fn settle_canonical_in(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        run_id: &str,
        outcome: RunStatus,
    ) -> StoreResult<()> {
        if matches!(
            outcome,
            RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
        ) {
            rakazo_db::run_cancellation::settle_canonical_run(
                &mut *tx,
                run_id,
                status_str(outcome),
                None,
            )
            .await
            .map_err(db_err)?;
        } else if matches!(
            outcome,
            RunStatus::WaitingInput | RunStatus::WaitingTakeover
        ) {
            // Non-terminal mirror: canonical status follows the pause
            // (TS `pauseForTakeover` sets the run row itself), with
            // completedAt left unset as on the approval pause.
            sqlx::query(
                "UPDATE runs SET status = $2, \"updatedAt\" = statement_timestamp() \
                 WHERE id = $1 AND status NOT IN ('completed', 'failed', 'cancelled')",
            )
            .bind(run_id)
            .bind(status_str(outcome))
            .execute(&mut **tx)
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn get_in<'e>(
        &self,
        exec: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
        run_id: &str,
    ) -> StoreResult<Option<RunRecord>> {
        let row = sqlx::query(
            "SELECT run_id, bot_id, thread_id, prompt, model_provider, model_id, script, \
                    status, status_history, fence, events, checkpoint \
             FROM public.rakazo_runs WHERE run_id = $1",
        )
        .bind(run_id)
        .fetch_optional(exec)
        .await
        .map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(decode_record(&row)?)),
            None => Ok(None),
        }
    }

    /// Insert (or replace) a run record, as seeded by `enqueue_run`.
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
        let mut tx = self.begin_system("insert a run record").await?;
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
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    pub async fn get(&self, run_id: &str) -> StoreResult<Option<RunRecord>> {
        let mut tx = self.begin_system("read a run record").await?;
        let record = self.get_in(&mut *tx, run_id).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(record)
    }

    pub async fn status(&self, run_id: &str) -> StoreResult<Option<RunStatus>> {
        let mut tx = self.begin_system("read a run status").await?;
        let row = sqlx::query("SELECT status FROM public.rakazo_runs WHERE run_id = $1")
            .bind(run_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        match row {
            Some(row) => Ok(Some(status_parse(
                &column::<String>(&row, "status").map_err(db_err)?,
            )?)),
            None => Ok(None),
        }
    }

    pub async fn len(&self) -> StoreResult<usize> {
        let mut tx = self.begin_system("count runs").await?;
        let row = sqlx::query("SELECT count(*) AS n FROM public.rakazo_runs")
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(column::<i64>(&row, "n").map_err(db_err)?.max(0) as usize)
    }

    pub async fn transition(&self, run_id: &str, to: RunStatus) -> StoreResult<()> {
        let mut tx = self.begin_system("transition a run").await?;
        let mut record = self
            .get_in(&mut *tx, run_id)
            .await?
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        assert_transition(record.status, to)?;
        let from = record.status;
        let expected_fence = record.fence;
        record.status_history.push(to);
        let history = serde_json::json!(
            record
                .status_history
                .iter()
                .map(|s| status_str(*s))
                .collect::<Vec<_>>()
        );
        let result = sqlx::query(
            "UPDATE public.rakazo_runs SET status=$2, status_history=$3, fence=$4, updated_at=now() \
             WHERE run_id=$1 AND status=$5 AND fence=$6",
        )
        .bind(run_id)
        .bind(status_str(to))
        .bind(&history)
        .bind(next_fence(expected_fence))
        .bind(status_str(from))
        .bind(expected_fence)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(StoreError::ConcurrentTransition);
        }
        Self::settle_canonical_in(&mut tx, run_id, to).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(())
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

    async fn record_raw(&self, run_id: &str, kind: &str, payload: Value) -> StoreResult<()> {
        let mut tx = self.begin_system("record a run event").await?;
        let mut record = self
            .get_in(&mut *tx, run_id)
            .await?
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        let seq = record.events.len() as u64;
        record.events.push(RecordedRunEvent {
            seq,
            kind: kind.to_string(),
            payload,
        });
        let events = encode(&record.events)?;
        sqlx::query("UPDATE public.rakazo_runs SET events=$2, updated_at=now() WHERE run_id=$1")
            .bind(run_id)
            .bind(events)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    // -- Fenced variants (`H4`): every write carries the lease's fence in
    // its WHERE clause, so a superseded worker affects zero rows.

    pub async fn transition_fenced(
        &self,
        run_id: &str,
        to: RunStatus,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_system("transition a run (fenced)").await?;
        let mut record = self
            .get_in(&mut *tx, run_id)
            .await?
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        if record.fence != expected_fence {
            return Ok(false);
        }
        assert_transition(record.status, to)?;
        record.status = to;
        record.status_history.push(to);
        record.fence = next_fence(record.fence);
        let history = serde_json::json!(
            record
                .status_history
                .iter()
                .map(|s| status_str(*s))
                .collect::<Vec<_>>()
        );
        let done = sqlx::query(
            "UPDATE public.rakazo_runs SET status=$2, status_history=$3, fence=$4, updated_at=now() \
             WHERE run_id=$1 AND fence=$5",
        )
        .bind(run_id)
        .bind(status_str(to))
        .bind(&history)
        .bind(record.fence)
        .bind(expected_fence)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if done.rows_affected() > 0 {
            Self::settle_canonical_in(&mut tx, run_id, to).await?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(done.rows_affected() > 0)
    }

    /// Approval pause (H5-rest step 2): fenced move to `waiting_input`
    /// with the pending-call checkpoint in the same UPDATE.
    pub async fn pause_for_approval_fenced(
        &self,
        run_id: &str,
        expected_fence: i64,
        checkpoint: Value,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_system("pause a run for approval").await?;
        let mut record = self
            .get_in(&mut *tx, run_id)
            .await?
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        if record.fence != expected_fence {
            return Ok(false);
        }
        assert_transition(record.status, RunStatus::WaitingInput)?;
        record.status = RunStatus::WaitingInput;
        record.status_history.push(RunStatus::WaitingInput);
        record.fence = next_fence(record.fence);
        let history = serde_json::json!(
            record
                .status_history
                .iter()
                .map(|s| status_str(*s))
                .collect::<Vec<_>>()
        );
        let done = sqlx::query(
            "UPDATE public.rakazo_runs SET status=$2, status_history=$3, fence=$4, checkpoint=$5, updated_at=now() \
             WHERE run_id=$1 AND fence=$6",
        )
        .bind(run_id)
        .bind(status_str(RunStatus::WaitingInput))
        .bind(&history)
        .bind(record.fence)
        .bind(&checkpoint)
        .bind(expected_fence)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if done.rows_affected() > 0 {
            // Non-terminal mirror: canonical status follows the pause,
            // completedAt stays unset (T5).
            sqlx::query(
                "UPDATE runs SET status = 'waiting_input', \"updatedAt\" = statement_timestamp() \
                 WHERE id = $1 AND status NOT IN ('completed', 'failed', 'cancelled')",
            )
            .bind(run_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(done.rows_affected() > 0)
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
        kind: &str,
        payload: Value,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_system("record a run event (fenced)").await?;
        let mut record = self
            .get_in(&mut *tx, run_id)
            .await?
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        if record.fence != expected_fence {
            return Ok(false);
        }
        let seq = record.events.len() as u64;
        record.events.push(RecordedRunEvent {
            seq,
            kind: kind.to_string(),
            payload,
        });
        let events = encode(&record.events)?;
        let done = sqlx::query(
            "UPDATE public.rakazo_runs SET events=$2, updated_at=now() \
             WHERE run_id=$1 AND fence=$3",
        )
        .bind(run_id)
        .bind(events)
        .bind(expected_fence)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(done.rows_affected() > 0)
    }

    /// Heartbeat: refresh `updated_at` only while the fence is current.
    pub async fn touch_fenced(&self, run_id: &str, expected_fence: i64) -> StoreResult<bool> {
        let mut tx = self.begin_system("touch a run (fenced)").await?;
        let done = sqlx::query(
            "UPDATE public.rakazo_runs SET updated_at=now() WHERE run_id=$1 AND fence=$2",
        )
        .bind(run_id)
        .bind(expected_fence)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(done.rows_affected() > 0)
    }

    /// Advance the fence for a reclaiming lease, returning the new fence.
    pub async fn bump_fence(&self, run_id: &str, expected_fence: i64) -> StoreResult<Option<i64>> {
        let mut tx = self.begin_system("bump a run fence").await?;
        let record = self
            .get_in(&mut *tx, run_id)
            .await?
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        if record.fence != expected_fence {
            return Ok(None);
        }
        let new_fence = next_fence(record.fence);
        let done = sqlx::query(
            "UPDATE public.rakazo_runs SET fence=$3, updated_at=now(),
                events=events || jsonb_build_array(jsonb_build_object(
                    'seq', jsonb_array_length(events), 'kind', $4::text, 'payload', '{}'::jsonb))
             WHERE run_id=$1 AND fence=$2",
        )
        .bind(run_id)
        .bind(expected_fence)
        .bind(new_fence)
        .bind(rakazo_db::public_tasks::RUN_ATTEMPT_RESET_EVENT)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok((done.rows_affected() > 0).then_some(new_fence))
    }
}

pub(crate) fn decode_status_history(value: Value) -> StoreResult<Vec<RunStatus>> {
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
