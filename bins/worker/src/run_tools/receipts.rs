//! Effect receipts for one run (moved out of
//! `execute.rs`, TOOL-5 step 6): durable PG rows on
//! the Postgres store kind, the shared in-memory set
//! on the memory kind (the legacy adapters path).

use std::sync::Arc;

use serde_json::Value;

use rakazo_adapters::tools_executor::{
    EffectReceiptUnavailable, EffectReceipts, MemoryEffectReceipts,
};
use rakazo_adapters::types::BoxFuture;
use rakazo_db::EffectReceiptRepository;

use crate::run_store::RunStore;

/// Postgres-backed effect receipts for one run.
struct PgEffectReceipts {
    repo: EffectReceiptRepository,
    run_id: String,
}

impl EffectReceipts for PgEffectReceipts {
    fn get<'a>(
        &'a self,
        effect_key: &'a str,
    ) -> BoxFuture<'a, Result<Option<Value>, EffectReceiptUnavailable>> {
        Box::pin(async move {
            self.repo.get(&self.run_id, effect_key).await.map_err(|_| {
                tracing::warn!(run_id = %self.run_id, class = "database", "effect receipt read failed");
                EffectReceiptUnavailable
            })
        })
    }

    fn record<'a>(
        &'a self,
        effect_key: &'a str,
        result: &'a Value,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.repo.record(&self.run_id, effect_key, result).await.is_err() {
                tracing::warn!(run_id = %self.run_id, class = "database", "effect receipt write failed");
            }
        })
    }
}

/// Receipts for one run: durable PG rows on the Postgres
/// store kind, the shared in-memory set on the memory kind.
pub async fn receipts_for_run(
    store: &RunStore,
    run_id: &str,
    memory_receipts: &Arc<MemoryEffectReceipts>,
) -> Arc<dyn EffectReceipts> {
    match store {
        RunStore::Pg(pg) => {
            let repo = EffectReceiptRepository::new(pg.pool().clone());
            Arc::new(PgEffectReceipts {
                repo,
                run_id: run_id.to_owned(),
            })
        }
        RunStore::Memory(_) => memory_receipts.clone(),
    }
}
