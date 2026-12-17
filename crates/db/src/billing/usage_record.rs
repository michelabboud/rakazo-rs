//! The canonical usage record (BIL-3, U1–U8): insert the
//! observation once per call, settle the hold, and track
//! reconciliation state. TS root:
//! `packages/db/src/billing/usage.ts`.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

use crate::system_tx::Isolation;

use super::model_charge::{
    RECONCILED_ESTIMATE_COST_SOURCE, has_final_model_cost, settle_model_credits_tx,
};
use super::{LedgerError, new_entry_id, transact_attempts};

/// The measured event half of a usage row (TS `UsageEvent`
/// observation). Token counts bind as BIGINT; the columns
/// are INTEGER, so an out-of-range provider number is a
/// database error, never a wrap.
#[derive(Clone, Default)]
pub struct UsageObservation {
    pub provider_request_id: Option<String>,
    pub provider: String,
    pub model: String,
    pub agent_id: Option<String>,
    pub operation_kind: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub cache_write_1h_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    pub cost_source: Option<String>,
    pub pricing_version: Option<String>,
    pub pricing_snapshot: Option<Value>,
    pub usage_source: Option<String>,
    /// `ModelBilling` as its stored string; absent leaves
    /// a stored value untouched on overwrite (U6).
    pub billing: Option<String>,
    pub call_id: Option<String>,
}

/// Who the usage is attributed to (TS `UsageAttribution`).
#[derive(Clone, Default)]
pub struct UsageAttribution {
    /// `"customer"` (default) or `"operator"`.
    pub funding_source: Option<String>,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: Option<String>,
    pub run_id: Option<String>,
    pub parent_run_id: Option<String>,
    pub operation_id: Option<String>,
    pub operation_kind: Option<String>,
}

struct StoredUsage {
    id: String,
    cost_usd: Option<f64>,
    cost_source: Option<String>,
    usage_source: Option<String>,
    provider_request_id: Option<String>,
}

/// The observation columns, in bind order. `billing` is
/// bound last and coalesced on update, as TS omits it
/// when the event carries none.
const OBSERVATION_COLUMNS: &str = r#""providerRequestId", "inputTokens", "outputTokens",
    "cacheReadTokens", "cacheWriteTokens", "cacheWrite1hTokens", "reasoningTokens",
    "totalTokens", "costUsd", "costSource", "pricingVersion", "pricingSnapshot",
    "usageSource""#;

macro_rules! bind_observation {
    ($query:expr, $event:expr) => {
        ($query)
            .bind($event.provider_request_id.as_deref())
            .bind($event.input_tokens)
            .bind($event.output_tokens)
            .bind($event.cache_read_tokens)
            .bind($event.cache_write_tokens)
            .bind($event.cache_write_1h_tokens)
            .bind($event.reasoning_tokens)
            .bind($event.total_tokens)
            .bind($event.cost_usd)
            .bind($event.cost_source.as_deref())
            .bind($event.pricing_version.as_deref())
            .bind($event.pricing_snapshot.clone())
            .bind($event.usage_source.as_deref())
    };
}

/// U1–U8: record one usage event. The transaction is
/// retried on serialization conflicts, three attempts in
/// all (U8, TS `withTransactionRetry`).
pub async fn record_usage(
    pool: &PgPool,
    event: &UsageObservation,
    attribution: &UsageAttribution,
    reconcile: bool,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let event = event.clone();
    let attribution = attribution.clone();
    transact_attempts(
        pool,
        "record model usage",
        Isolation::ReadCommitted,
        async move |conn| record_in_tx(conn, &event, &attribution, reconcile, now).await,
        3,
    )
    .await
}

async fn record_in_tx(
    conn: &mut PgConnection,
    event: &UsageObservation,
    attribution: &UsageAttribution,
    reconcile: bool,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let funding_source = attribution.funding_source.as_deref().unwrap_or("customer");
    let operation_kind = attribution
        .operation_kind
        .clone()
        .or_else(|| event.operation_kind.clone())
        .unwrap_or_else(|| "answer".to_owned());
    let insert = bind_observation!(
        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"INSERT INTO usage_records
                 (id, "fundingSource", provider, model, "spaceId", "userId", "botId",
                  "runId", "operationId", "parentRunId", {OBSERVATION_COLUMNS},
                  billing, "callId", "operationKind", "agentId")
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10,
                       $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23,
                       $24, $25, $26, $27)
               ON CONFLICT ("callId") DO NOTHING"#
        )))
        .bind(new_entry_id()?)
        .bind(funding_source)
        .bind(&event.provider)
        .bind(&event.model)
        .bind(&attribution.space_id)
        .bind(&attribution.user_id)
        .bind(attribution.bot_id.as_deref())
        .bind(attribution.run_id.as_deref())
        .bind(attribution.operation_id.as_deref())
        .bind(attribution.parent_run_id.as_ref().or(attribution.run_id.as_ref())),
        event
    );
    insert
        .bind(event.billing.as_deref())
        .bind(event.call_id.as_deref())
        .bind(&operation_kind)
        .bind(event.agent_id.as_deref())
        .execute(&mut *conn)
        .await?;

    if funding_source == "operator" {
        if reconcile && let Some(call_id) = &event.call_id {
            let update = bind_observation!(
                sqlx::query(
                    r#"UPDATE usage_records SET
                         "providerRequestId" = $4, "inputTokens" = $5,
                         "outputTokens" = $6, "cacheReadTokens" = $7,
                         "cacheWriteTokens" = $8, "cacheWrite1hTokens" = $9,
                         "reasoningTokens" = $10, "totalTokens" = $11,
                         "costUsd" = $12, "costSource" = $13,
                         "pricingVersion" = $14, "pricingSnapshot" = $15,
                         "usageSource" = $16, billing = COALESCE($17, billing)
                       WHERE "callId" = $1 AND "fundingSource" = 'operator'
                         AND "userId" = $2 AND "spaceId" = $3"#,
                )
                .bind(call_id)
                .bind(&attribution.user_id)
                .bind(&attribution.space_id),
                event
            );
            update
                .bind(event.billing.as_deref())
                .execute(&mut *conn)
                .await?;
        }
        return Ok(());
    }
    record_customer(conn, event, attribution, reconcile, now).await
}

/// U3–U7: match the reservation, apply the corrects/keeps
/// rules, settle, and stamp the entry state.
async fn record_customer(
    conn: &mut PgConnection,
    event: &UsageObservation,
    attribution: &UsageAttribution,
    reconcile: bool,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let Some(call_id) = &event.call_id else {
        return Ok(());
    };
    let entry = sqlx::query(
        r#"SELECT id, "userId", "spaceId", provider, model, pending,
                  "reconciliationState"
           FROM model_credit_entries WHERE "callId" = $1"#,
    )
    .bind(call_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(entry) = entry else {
        return Ok(());
    };
    let entry_id: String = entry.try_get("id")?;
    let entry_user: Option<String> = entry.try_get("userId")?;
    let entry_space: Option<String> = entry.try_get("spaceId")?;
    let entry_provider: Option<String> = entry.try_get("provider")?;
    let entry_model: Option<String> = entry.try_get("model")?;
    if entry_user.as_deref() != Some(attribution.user_id.as_str())
        || entry_space.as_deref() != Some(attribution.space_id.as_str())
        || entry_provider.as_deref() != Some(event.provider.as_str())
        || entry_model.as_deref() != Some(event.model.as_str())
    {
        return Err(LedgerError::UsageAttributionMismatch);
    }
    let pending: bool = entry.try_get("pending")?;
    let state: Option<String> = entry.try_get("reconciliationState")?;

    let stored_row = sqlx::query(
        r#"SELECT id, "costUsd", "costSource", "usageSource", "providerRequestId"
           FROM usage_records WHERE "callId" = $1"#,
    )
    .bind(call_id)
    .fetch_one(&mut *conn)
    .await?;
    let stored = StoredUsage {
        id: stored_row.try_get("id")?,
        cost_usd: stored_row.try_get("costUsd")?,
        cost_source: stored_row.try_get("costSource")?,
        usage_source: stored_row.try_get("usageSource")?,
        provider_request_id: stored_row.try_get("providerRequestId")?,
    };

    // U4: a late real cost replaces a reconciler estimate;
    // a reconciler estimate never replaces a recorded cost.
    let corrects = !reconcile
        && stored.cost_source.as_deref() == Some(RECONCILED_ESTIMATE_COST_SOURCE)
        && event.cost_usd.is_some()
        && event.cost_source.as_deref() != Some(RECONCILED_ESTIMATE_COST_SOURCE);
    let keeps = reconcile
        && event.cost_source.as_deref() == Some(RECONCILED_ESTIMATE_COST_SOURCE)
        && stored.cost_usd.is_some()
        && stored.cost_source.as_deref() != Some(RECONCILED_ESTIMATE_COST_SOURCE);

    // U5: a final recorded cost stands; a complete entry
    // ignores repeats that neither reconcile nor correct.
    if (keeps
        && has_final_model_cost(
            stored.cost_usd,
            stored.cost_source.as_deref(),
            stored.usage_source.as_deref(),
        ))
        || (!pending && state.as_deref() == Some("complete") && !reconcile && !corrects)
    {
        return Ok(());
    }

    // U6: overwrite, or only relabel the cost source.
    let effective = if keeps {
        sqlx::query(
            r#"UPDATE usage_records SET "costSource" = $2 WHERE id = $1"#,
        )
        .bind(&stored.id)
        .bind(RECONCILED_ESTIMATE_COST_SOURCE)
        .execute(&mut *conn)
        .await?;
        StoredUsage {
            cost_source: Some(RECONCILED_ESTIMATE_COST_SOURCE.to_owned()),
            ..stored
        }
    } else if reconcile || corrects {
        overwrite_observation(conn, event, &stored.id).await?;
        StoredUsage {
            id: stored.id.clone(),
            cost_usd: event.cost_usd,
            cost_source: event.cost_source.clone(),
            usage_source: event.usage_source.clone(),
            provider_request_id: event.provider_request_id.clone(),
        }
    } else {
        stored
    };

    // U7: settle at the stored cost, then stamp the entry.
    settle_model_credits_tx(
        conn,
        &entry_id,
        effective.cost_usd,
        reconcile || corrects,
        now,
    )
    .await?;
    let complete = corrects
        || has_final_model_cost(
            effective.cost_usd,
            effective.cost_source.as_deref(),
            effective.usage_source.as_deref(),
        );
    sqlx::query(
        r#"UPDATE model_credit_entries SET
             "reconciliationState" = $2,
             "providerRequestId" = COALESCE($3, "providerRequestId"),
             "nextReconcileAt" = CASE WHEN $4 THEN NULL ELSE "nextReconcileAt" END
           WHERE id = $1"#,
    )
    .bind(&entry_id)
    .bind(if complete { "complete" } else { "pending" })
    .bind(effective.provider_request_id.as_deref())
    .bind(complete)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// U6 overwrite: every observation column takes the
/// event's value, except billing, which an absent event
/// billing leaves untouched.
async fn overwrite_observation(
    conn: &mut PgConnection,
    event: &UsageObservation,
    usage_id: &str,
) -> Result<(), LedgerError> {
    let update = bind_observation!(
        sqlx::query(
            r#"UPDATE usage_records SET
                 "providerRequestId" = $2, "inputTokens" = $3,
                 "outputTokens" = $4, "cacheReadTokens" = $5,
                 "cacheWriteTokens" = $6, "cacheWrite1hTokens" = $7,
                 "reasoningTokens" = $8, "totalTokens" = $9,
                 "costUsd" = $10, "costSource" = $11,
                 "pricingVersion" = $12, "pricingSnapshot" = $13,
                 "usageSource" = $14, billing = COALESCE($15, billing)
               WHERE id = $1"#,
        )
        .bind(usage_id),
        event
    );
    update
        .bind(event.billing.as_deref())
        .execute(&mut *conn)
        .await?;
    Ok(())
}
