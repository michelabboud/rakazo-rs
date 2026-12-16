//! Durable tool-effect receipts (H5-rest step 2).
//! TS source: ~/projects/rakazo/packages/adapters/src/approvals/approval-effect.ts
//! (`DuplicateEffectGate`: an effect already performed for a run is never
//! run again on replay/reclaim; the receipt outlives the attempt.)
//!
//! Keyed by `(run_id, effect_key)` where the effect key is TS
//! `approvalEffectKey` (`run:tool:sha256(stableJson(args))`, computed in
//! rakazo-adapters `tools_executor`). The result payload is the recorded
//! tool result (or its error envelope) replayed verbatim on a duplicate.

use serde_json::Value as JsonValue;
use sqlx::PgPool;
use sqlx::postgres::PgRow;

use crate::error::{DbError, Result};
use crate::pg_row::column;

/// Private effect-receipt table (no TS twin table: TS keeps receipts in
/// its run/approval stores; the plan prefers existing checkpoint storage
/// when TS-compatible, otherwise a private unique effect table).
pub const CREATE_EFFECT_RECEIPTS_TABLE_SQL: &str = "\
CREATE TABLE IF NOT EXISTS public.tool_effect_receipts (\
  run_id text NOT NULL, \
  effect_key text NOT NULL, \
  result jsonb NOT NULL, \
  created_at timestamptz NOT NULL DEFAULT now(), \
  PRIMARY KEY (run_id, effect_key)\
)";

/// Postgres-backed effect receipts shared across worker replicas/reclaims.
#[derive(Clone)]
pub struct EffectReceiptRepository {
    pool: PgPool,
}

impl EffectReceiptRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Install the receipt table. Idempotent.
    pub async fn ensure_schema(&self) -> Result<()> {
        sqlx::raw_sql(CREATE_EFFECT_RECEIPTS_TABLE_SQL)
            .execute(&self.pool)
            .await
            .map_err(DbError::from)?;
        Ok(())
    }

    // S5: tool_effect_receipts carries a system-only RLS policy from
    // migration 0010; the worker has no tenant context, so reads and
    // writes run in a system transaction.

    /// The recorded result for one effect, if it already completed.
    pub async fn get(&self, run_id: &str, effect_key: &str) -> Result<Option<JsonValue>> {
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "read an effect receipt",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        let row = sqlx::query(
            "SELECT result FROM public.tool_effect_receipts WHERE run_id = $1 AND effect_key = $2",
        )
        .bind(run_id)
        .bind(effect_key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(DbError::from)?;
        tx.commit().await?;
        row.as_ref().map(read_result).transpose()
    }

    /// Record a completed effect. First writer wins; duplicates are no-ops.
    pub async fn record(&self, run_id: &str, effect_key: &str, result: &JsonValue) -> Result<()> {
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "record an effect receipt",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        sqlx::query(
            "INSERT INTO public.tool_effect_receipts (run_id, effect_key, result) VALUES ($1,$2,$3) \
             ON CONFLICT (run_id, effect_key) DO NOTHING",
        )
        .bind(run_id)
        .bind(effect_key)
        .bind(result)
        .execute(&mut *tx)
        .await
        .map_err(DbError::from)?;
        tx.commit().await?;
        Ok(())
    }
}

fn read_result(row: &PgRow) -> Result<JsonValue> {
    Ok(column(row, "result")?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn pg_effect_receipt_distinguishes_json_null_from_a_missing_value() {
        let url = std::env::var("TEST_DATABASE_URL").expect("requires TEST_DATABASE_URL");
        let pool = PgPool::connect(&url).await.unwrap();
        let stored = sqlx::query("SELECT 'null'::jsonb AS result")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(read_result(&stored).unwrap(), JsonValue::Null);
        for query in [
            "SELECT NULL::jsonb AS result",
            "SELECT 1::int AS result",
            "SELECT 1 AS other",
        ] {
            let row = sqlx::query(sqlx::AssertSqlSafe(query))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert!(read_result(&row).is_err());
        }
        pool.close().await;
    }
}
