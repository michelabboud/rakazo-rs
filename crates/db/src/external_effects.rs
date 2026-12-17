//! Rows of `external_effects` for tool calls (TOOL-1):
//! TS `run-effects.ts` recording over the status machine of
//! `external-effect-status.ts`. Three short transactions per
//! call in the executor (record, claim, complete); every write
//! here runs inside one the caller opened under its lease
//! check. Rows with `kind = 'runtime_checkpoint'` belong to
//! the saved turn (TOOL-3): this module never writes them and
//! callers must not act on them here.

use chrono::NaiveDateTime;
use serde_json::Value;
use sqlx::{PgConnection, PgPool};

use crate::error::{DbError, Result};
use crate::pg_row::column;
use crate::system_tx::{Isolation, begin};

/// The saved turn's row kind (TOOL-3); never a tool effect.
pub const CHECKPOINT_KIND: &str = "runtime_checkpoint";

/// Approval lifecycle of one tool effect row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EffectStatus {
    Intended,
    Approved,
    Denied,
    Executing,
    Completed,
    Uncertain,
}

impl EffectStatus {
    pub const ALL: [EffectStatus; 6] = [
        EffectStatus::Intended,
        EffectStatus::Approved,
        EffectStatus::Denied,
        EffectStatus::Executing,
        EffectStatus::Completed,
        EffectStatus::Uncertain,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            EffectStatus::Intended => "intended",
            EffectStatus::Approved => "approved",
            EffectStatus::Denied => "denied",
            EffectStatus::Executing => "executing",
            EffectStatus::Completed => "completed",
            EffectStatus::Uncertain => "uncertain",
        }
    }

    /// `None` for a status this lifecycle does not own (media
    /// job states, the checkpoint kind): an error for the run,
    /// never a reason to run the tool.
    pub fn parse(raw: &str) -> Option<EffectStatus> {
        EffectStatus::ALL.into_iter().find(|status| status.as_str() == raw)
    }

    /// The states `to` may be reached from (TS
    /// `approvalEffectStatusSources`): every write's `WHERE
    /// status` is built from this table.
    pub fn sources(to: EffectStatus) -> &'static [EffectStatus] {
        match to {
            EffectStatus::Approved => &[EffectStatus::Intended],
            EffectStatus::Denied => &[EffectStatus::Intended],
            EffectStatus::Executing => &[EffectStatus::Intended, EffectStatus::Approved],
            EffectStatus::Completed => &[EffectStatus::Intended, EffectStatus::Executing],
            EffectStatus::Uncertain => &[EffectStatus::Executing],
            EffectStatus::Intended => &[EffectStatus::Executing],
        }
    }

    pub fn allowed_to(self, to: EffectStatus) -> bool {
        EffectStatus::sources(to).contains(&self)
    }
}

/// One `external_effects` row. `status` stays the stored text;
/// [`EffectRow::status`] parses it into the approval lifecycle.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectRow {
    pub id: String,
    pub space_id: String,
    pub run_id: String,
    pub kind: String,
    pub idempotency_key: String,
    pub status: String,
    pub request: Value,
    pub result: Option<Value>,
    pub batch_actions: Option<Value>,
    pub review_decision: Option<String>,
    pub review_reason: Option<String>,
    pub review_model: Option<String>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

impl EffectRow {
    pub fn status(&self) -> Option<EffectStatus> {
        EffectStatus::parse(&self.status)
    }

    pub fn is_checkpoint(&self) -> bool {
        self.kind == CHECKPOINT_KIND || self.status == CHECKPOINT_KIND
    }
}

fn row_to_effect(row: &sqlx::postgres::PgRow) -> Result<EffectRow> {
    Ok(EffectRow {
        id: column(row, "id")?,
        space_id: column(row, "space_id")?,
        run_id: column(row, "run_id")?,
        kind: column(row, "kind")?,
        idempotency_key: column(row, "idempotency_key")?,
        status: column(row, "status")?,
        request: column(row, "request")?,
        result: column(row, "result")?,
        batch_actions: column(row, "batch_actions")?,
        review_decision: column(row, "review_decision")?,
        review_reason: column(row, "review_reason")?,
        review_model: column(row, "review_model")?,
        created_at: column(row, "created_at")?,
        updated_at: column(row, "updated_at")?,
    })
}

const EFFECT_COLUMNS: &str = r#"id, "spaceId" AS space_id, "runId" AS run_id, kind,
    "idempotencyKey" AS idempotency_key, status, request, result,
    "batchActions" AS batch_actions, "reviewDecision" AS review_decision,
    "reviewReason" AS review_reason, "reviewModel" AS review_model,
    "createdAt" AS created_at, "updatedAt" AS updated_at"#;

/// Whether `error` is the unique index on `idempotencyKey`.
pub fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

/// The row for one effect id, in a system transaction.
pub async fn find_by_id(pool: &PgPool, id: &str) -> Result<Option<EffectRow>> {
    let mut tx = begin(pool, "read a tool effect row", Isolation::ReadCommitted)
        .await
        .map_err(DbError::from)?;
    let sql = format!("SELECT {EFFECT_COLUMNS} FROM external_effects WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(DbError::from)?;
    tx.commit().await.map_err(DbError::from)?;
    row.as_ref().map(row_to_effect).transpose()
}

/// The row for one idempotency key, in a system transaction
/// (the worker holds no tenant context for another run's row).
pub async fn find_by_key(pool: &PgPool, key: &str) -> Result<Option<EffectRow>> {
    let mut tx = begin(pool, "read a tool effect row", Isolation::ReadCommitted)
        .await
        .map_err(DbError::from)?;
    let sql = format!("SELECT {EFFECT_COLUMNS} FROM external_effects WHERE \"idempotencyKey\" = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(DbError::from)?;
    tx.commit().await.map_err(DbError::from)?;
    row.as_ref().map(row_to_effect).transpose()
}

/// What a recording inserts (status `intended`).
pub struct NewEffect<'a> {
    pub id: &'a str,
    pub space_id: &'a str,
    pub run_id: &'a str,
    pub kind: &'a str,
    pub idempotency_key: &'a str,
    pub request: &'a Value,
    pub batch_actions: Option<&'a Value>,
}

/// Insert the `intended` row in the caller's transaction. A
/// unique violation (another worker recorded the same key)
/// surfaces as [`DbError`] for the caller to re-read and take
/// the reuse path.
pub async fn record_in(tx: &mut PgConnection, effect: &NewEffect<'_>) -> Result<EffectRow> {
    let sql = format!(
        r#"INSERT INTO external_effects
             (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "batchActions", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'intended', $6, $7, now())
           RETURNING {EFFECT_COLUMNS}"#
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(effect.id)
        .bind(effect.space_id)
        .bind(effect.run_id)
        .bind(effect.kind)
        .bind(effect.idempotency_key)
        .bind(effect.request)
        .bind(effect.batch_actions)
        .fetch_one(&mut *tx)
        .await
        .map_err(DbError::from)?;
    row_to_effect(&row)
}

/// Move `id` from `from` to `to` when the transition table
/// allows it; one row changed says the claim landed.
pub async fn claim_in(
    tx: &mut PgConnection,
    id: &str,
    from: EffectStatus,
    to: EffectStatus,
) -> Result<bool> {
    if !from.allowed_to(to) {
        return Ok(false);
    }
    let changed = sqlx::query(
        r#"UPDATE external_effects SET status = $3, "updatedAt" = now()
           WHERE id = $1 AND status = $2"#,
    )
    .bind(id)
    .bind(from.as_str())
    .bind(to.as_str())
    .execute(&mut *tx)
    .await
    .map_err(DbError::from)?;
    Ok(changed.rows_affected() == 1)
}

/// Store `result` and move `id` from `from` to `to` (the
/// handler-completes-in-its-transaction path).
pub async fn settle_in(
    tx: &mut PgConnection,
    id: &str,
    from: EffectStatus,
    to: EffectStatus,
    result: Option<&Value>,
) -> Result<bool> {
    if !from.allowed_to(to) {
        return Ok(false);
    }
    let changed = sqlx::query(
        r#"UPDATE external_effects SET status = $3, result = $4, "updatedAt" = now()
           WHERE id = $1 AND status = $2"#,
    )
    .bind(id)
    .bind(from.as_str())
    .bind(to.as_str())
    .bind(result)
    .execute(&mut *tx)
    .await
    .map_err(DbError::from)?;
    Ok(changed.rows_affected() == 1)
}

/// Complete `id` from `from` with its stored result.
pub async fn complete_in(
    tx: &mut PgConnection,
    id: &str,
    from: EffectStatus,
    value: &Value,
) -> Result<bool> {
    settle_in(tx, id, from, EffectStatus::Completed, Some(value)).await
}

/// Settle an interrupted `executing` row as `uncertain` with
/// the text the model reads.
pub async fn settle_uncertain(
    tx: &mut PgConnection,
    id: &str,
    result: &Value,
) -> Result<bool> {
    settle_in(tx, id, EffectStatus::Executing, EffectStatus::Uncertain, Some(result)).await
}

/// The gate's decision in the caller's transaction: `intended`
/// to `approved` or `denied`, with the refusal result when
/// denied. Review fields stay for TOOL-5's reviewer.
pub async fn decide_in(
    tx: &mut PgConnection,
    id: &str,
    to: EffectStatus,
    result: Option<&Value>,
) -> Result<bool> {
    settle_in(tx, id, EffectStatus::Intended, to, result).await
}

/// One approved effect awaiting replay (kind, stored
/// request, idempotency key).
#[derive(Clone, Debug)]
pub struct ApprovedEffect {
    pub kind: String,
    pub request: serde_json::Value,
    pub idempotency_key: String,
}

/// Approved rows of a run in replay order (TS
/// `APPROVED_EFFECT_REPLAY_ORDER`: createdAt, then id).
pub async fn approved_for_run(pool: &PgPool, run_id: &str) -> Result<Vec<ApprovedEffect>> {
    let mut tx = begin(pool, "read approved tool effects", Isolation::ReadCommitted)
        .await
        .map_err(DbError::from)?;
    let rows = sqlx::query(
        r#"SELECT kind, request, "idempotencyKey" AS idempotency_key
           FROM external_effects
           WHERE "runId" = $1 AND status = 'approved'
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(run_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(DbError::from)?;
    tx.commit().await.map_err(DbError::from)?;
    let mut effects = Vec::with_capacity(rows.len());
    for row in &rows {
        effects.push(ApprovedEffect {
            kind: column(row, "kind")?,
            request: column(row, "request")?,
            idempotency_key: column(row, "idempotency_key")?,
        });
    }
    Ok(effects)
}

/// Denied rows of one run and kind (what the gate already
/// refused this run may be told about).
pub async fn denied_requests(pool: &PgPool, run_id: &str, kind: &str) -> Result<Vec<EffectRow>> {
    let mut tx = begin(pool, "read denied tool effects", Isolation::ReadCommitted)
        .await
        .map_err(DbError::from)?;
    let sql = format!(
        "SELECT {EFFECT_COLUMNS} FROM external_effects \
         WHERE \"runId\" = $1 AND kind = $2 AND status = 'denied' ORDER BY \"createdAt\", id"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(run_id)
        .bind(kind)
        .fetch_all(&mut *tx)
        .await
        .map_err(DbError::from)?;
    tx.commit().await.map_err(DbError::from)?;
    rows.iter().map(row_to_effect).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_table_matches_ts() {
        // TS approvalTransitions (external-effect-status.ts).
        let expected: [(EffectStatus, &[EffectStatus]); 6] = [
            (
                EffectStatus::Intended,
                &[EffectStatus::Approved, EffectStatus::Denied, EffectStatus::Executing, EffectStatus::Completed],
            ),
            (EffectStatus::Approved, &[EffectStatus::Executing]),
            (EffectStatus::Denied, &[]),
            (
                EffectStatus::Executing,
                &[EffectStatus::Completed, EffectStatus::Uncertain, EffectStatus::Intended],
            ),
            (EffectStatus::Completed, &[]),
            (EffectStatus::Uncertain, &[]),
        ];
        for (from, tos) in expected {
            for to in EffectStatus::ALL {
                assert_eq!(from.allowed_to(to), tos.contains(&to), "{from:?} -> {to:?}");
                assert_eq!(
                    EffectStatus::sources(to).contains(&from),
                    from.allowed_to(to),
                    "sources({to:?}) agrees for {from:?}"
                );
            }
        }
    }

    #[test]
    fn status_round_trips_and_rejects_foreign_states() {
        for status in EffectStatus::ALL {
            assert_eq!(EffectStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(EffectStatus::parse("media_polling"), None);
        assert_eq!(EffectStatus::parse("runtime_checkpoint"), None);
        assert_eq!(EffectStatus::parse(""), None);
    }
}
