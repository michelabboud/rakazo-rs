//! `usage.list`, `usage.summary` and `usage.breakdown`
//! over Postgres (BIL-4): the caller's own customer
//! rows in the current space for list and summary
//! (U1-U4), and the cross-space breakdown in one
//! statement (B1-B10; `rakazo_db::billing::usage_reads`).
//! Answers are built as JSON values so unknown figures
//! arrive as `null` keys (the contracts types skip
//! them) and whole costs print as integers (TS prints
//! `12`, never `12.0`).

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_contracts::billing::{UsageBreakdown, UsageBreakdownInput, UsageDateRange};
use rakazo_db::billing::usage_reads::{
    UsageRecordRow, complete_sums, list_usage, usage_breakdown, usage_summary_models,
    usage_summary_runs, usage_summary_sums,
};

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

#[derive(Clone)]
pub struct UsagePgState {
    pool: PgPool,
}

/// The Postgres `usage.*` router, mounted before the
/// billing router so these procedures win in PG mode.
pub fn router_pg(pool: PgPool) -> Router {
    Router::new()
        .route("/rpc/usage/list", post(list_h))
        .route("/rpc/usage/summary", post(summary_h))
        .route("/rpc/usage/breakdown", post(breakdown_h))
        .with_state(UsagePgState { pool })
}

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: "INTERNAL",
        message: error.to_string(),
        status: 500,
    }
}

fn respond(result: Result<Value, RpcError>) -> Response {
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (
                status,
                Json(json!({ "code": err.code, "message": err.message, "status": err.status })),
            )
                .into_response()
        }
    }
}

/// A cost as TS prints it: whole dollars as integers.
fn cost_value(cost: Option<f64>) -> Value {
    match cost {
        None => Value::Null,
        Some(value) if value.fract() == 0.0 && value.abs() < 9.0e15 => json!(value as i64),
        Some(value) => json!(value),
    }
}

fn opt_int(value: Option<i64>) -> Value {
    match value {
        Some(number) => json!(number),
        None => Value::Null,
    }
}

fn opt_text(value: &Option<String>) -> Value {
    match value {
        Some(text) => json!(text),
        None => Value::Null,
    }
}

fn record_json(row: &UsageRecordRow) -> Value {
    json!({
        "id": row.id,
        "botId": opt_text(&row.bot_id),
        "runId": opt_text(&row.run_id),
        "provider": row.provider,
        "model": row.model,
        "inputTokens": opt_int(row.input_tokens),
        "outputTokens": opt_int(row.output_tokens),
        "cacheReadTokens": opt_int(row.cache_read_tokens),
        "cacheWriteTokens": opt_int(row.cache_write_tokens),
        "cacheWrite1hTokens": opt_int(row.cache_write_1h_tokens),
        "reasoningTokens": opt_int(row.reasoning_tokens),
        "totalTokens": opt_int(row.total_tokens),
        "costUsd": cost_value(row.cost_usd),
        "costSource": opt_text(&row.cost_source),
        "pricingVersion": opt_text(&row.pricing_version),
        "usageSource": opt_text(&row.usage_source),
        "callId": opt_text(&row.call_id),
        "operationId": opt_text(&row.operation_id),
        "operationKind": opt_text(&row.operation_kind),
        "parentRunId": opt_text(&row.parent_run_id),
        "agentId": opt_text(&row.agent_id),
        "createdAt": row.created_at,
    })
}

async fn list_h(
    State(state): State<UsagePgState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            let rows = list_usage(&state.pool, actor.space_id.as_str(), actor.user_id.as_str())
                .await
                .map_err(internal)?;
            Ok(Value::Array(rows.iter().map(record_json).collect()))
        }
        .await,
    )
}

fn totals_json(
    input: Option<i64>,
    output: Option<i64>,
    total: Option<i64>,
    cost: Option<f64>,
    calls: i64,
) -> Value {
    json!({
        "inputTokens": opt_int(input),
        "outputTokens": opt_int(output),
        "totalTokens": opt_int(total),
        "costUsd": cost_value(cost),
        "modelCalls": calls,
    })
}

async fn summary_h(
    State(state): State<UsagePgState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            let space_id = actor.space_id.as_str();
            let user_id = actor.user_id.as_str();
            let sums = usage_summary_sums(&state.pool, space_id, user_id)
                .await
                .map_err(internal)?;
            let (input, output, total, cost, calls) = complete_sums(&sums);
            let runs = usage_summary_runs(&state.pool, space_id, user_id)
                .await
                .map_err(internal)?;
            let mut models: Vec<Value> = Vec::new();
            let mut group_rows = usage_summary_models(&state.pool, space_id, user_id)
                .await
                .map_err(internal)?;
            // U4: total tokens descending (null as 0),
            // then calls descending.
            group_rows.sort_by(|a, b| {
                let a_total = complete_sums(&a.2).2.unwrap_or(0);
                let b_total = complete_sums(&b.2).2.unwrap_or(0);
                b_total
                    .cmp(&a_total)
                    .then_with(|| complete_sums(&b.2).4.cmp(&complete_sums(&a.2).4))
            });
            for (provider, model, group) in &group_rows {
                let (g_input, g_output, g_total, g_cost, g_calls) = complete_sums(group);
                let mut entry = totals_json(g_input, g_output, g_total, g_cost, g_calls);
                entry["provider"] = json!(provider);
                entry["model"] = json!(model);
                models.push(entry);
            }
            let mut answer = totals_json(input, output, total, cost, calls);
            answer["runs"] = json!(runs);
            answer["models"] = Value::Array(models);
            Ok(answer)
        }
        .await,
    )
}

fn breakdown_json(breakdown: &UsageBreakdown) -> Value {
    let totals = &breakdown.totals;
    let mut totals_value = totals_json(
        totals.input_tokens,
        totals.output_tokens,
        totals.total_tokens,
        totals.cost_usd,
        totals.model_calls,
    );
    totals_value["runs"] = json!(totals.runs);
    if let Some(partial) = totals.tokens_partial {
        totals_value["tokensPartial"] = json!(partial);
    }
    if let Some(unpriced) = totals.unpriced_calls {
        totals_value["unpricedCalls"] = json!(unpriced);
    }
    let with_totals = |mut entry: Value,
                       input: Option<i64>,
                       output: Option<i64>,
                       total: Option<i64>,
                       cost: Option<f64>,
                       calls: i64,
                       runs: Option<i64>|
     -> Value {
        entry["inputTokens"] = opt_int(input);
        entry["outputTokens"] = opt_int(output);
        entry["totalTokens"] = opt_int(total);
        entry["costUsd"] = cost_value(cost);
        entry["modelCalls"] = json!(calls);
        if let Some(runs) = runs {
            entry["runs"] = json!(runs);
        }
        entry
    };
    json!({
        "range": breakdown.range,
        "totals": totals_value,
        "modelOptions": breakdown.model_options.iter().map(|o| json!({
            "provider": o.provider, "model": o.model
        })).collect::<Vec<_>>(),
        "models": breakdown.models.iter().map(|m| with_totals(json!({
            "provider": m.provider, "model": m.model, "cachedTokens": opt_int(m.cached_tokens)
        }), m.input_tokens, m.output_tokens, m.total_tokens, m.cost_usd, m.model_calls, None)).collect::<Vec<_>>(),
        "routines": breakdown.routines.iter().map(|r| with_totals(json!({
            "id": r.id.as_ref().map(|id| id.as_str().to_owned()),
            "name": r.name,
            "botName": r.bot_name
        }), r.input_tokens, r.output_tokens, r.total_tokens, r.cost_usd, r.model_calls, Some(r.runs))).collect::<Vec<_>>(),
        "overTimeUnit": breakdown.over_time_unit,
        "overTime": breakdown.over_time.iter().map(|p| with_totals(json!({
            "date": p.date
        }), p.input_tokens, p.output_tokens, p.total_tokens, p.cost_usd, p.model_calls, None)).collect::<Vec<_>>(),
        "bots": breakdown.bots.iter().map(|b| with_totals(json!({
            "id": b.id.as_str(), "name": b.name, "deleted": b.deleted
        }), b.input_tokens, b.output_tokens, b.total_tokens, b.cost_usd, b.model_calls, Some(b.runs))).collect::<Vec<_>>(),
    })
}

async fn breakdown_h(
    State(state): State<UsagePgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            let input = envelope_input(&body)?;
            let parsed: UsageBreakdownInput = if input.is_null() {
                UsageBreakdownInput {
                    space_id: None,
                    bot_id: None,
                    provider: None,
                    model: None,
                    range: UsageDateRange::ThirtyDays,
                }
            } else {
                serde_json::from_value(input).map_err(|err| {
                    bad_request(format!("usage.breakdown input is invalid: {err}"))
                })?
            };
            if parsed.provider.as_deref() == Some("") || parsed.model.as_deref() == Some("") {
                return Err(bad_request(
                    "usage.breakdown provider and model must not be empty",
                ));
            }
            let breakdown = usage_breakdown(&state.pool, actor.user_id.as_str(), &parsed, None)
                .await
                .map_err(internal)?;
            Ok(breakdown_json(&breakdown))
        }
        .await,
    )
}
