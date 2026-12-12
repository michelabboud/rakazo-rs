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
use sqlx::Row;

use crate::error::{DbError, Result};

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

    /// The recorded result for one effect, if it already completed.
    pub async fn get(&self, run_id: &str, effect_key: &str) -> Result<Option<JsonValue>> {
        let row = sqlx::query("SELECT result FROM public.tool_effect_receipts WHERE run_id = $1 AND effect_key = $2")
            .bind(run_id)
            .bind(effect_key)
            .fetch_optional(&self.pool)
            .await
            .map_err(DbError::from)?;
        Ok(row.and_then(|r| r.try_get("result").ok()))
    }

    /// Record a completed effect. First writer wins; duplicates are no-ops.
    pub async fn record(&self, run_id: &str, effect_key: &str, result: &JsonValue) -> Result<()> {
        sqlx::query(
            "INSERT INTO public.tool_effect_receipts (run_id, effect_key, result) VALUES ($1,$2,$3) \
             ON CONFLICT (run_id, effect_key) DO NOTHING",
        )
        .bind(run_id)
        .bind(effect_key)
        .bind(result)
        .execute(&self.pool)
        .await
        .map_err(DbError::from)?;
        Ok(())
    }
}
