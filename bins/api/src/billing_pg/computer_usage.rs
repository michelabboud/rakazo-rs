//! Computer allowance spend (BIL-10, A11/A12/C1): the
//! hourly prices, hours left, and the per-computer
//! usage page. TS roots:
//! `packages/adapters/src/computers/sandbox/sandbox-allowance.ts`
//! and `apps/api/src/billing/computer-usage.ts`
//! (`readComputerUsage`).

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};

use rakazo_contracts::billing::{
    SANDBOX_HOURLY_COST_MICROS, parse_computer_size, sandbox_size_hourly_cost_micros,
};
use rakazo_db::billing::{
    SandboxAllowancePlan, sandbox_allowance_plan, sandbox_run_hours, sandbox_run_hours_by_computer,
};

/// The slice of the deployment's sandbox provider the
/// allowance reads (TS `SandboxProvider.describe().id`
/// and `billsWhileRunning`): the full provider trait
/// is not dyn-compatible, so production wraps the
/// created provider in this surface.
pub trait SandboxPricing: Send + Sync {
    /// The provider's kind (`describe().id`).
    fn kind(&self) -> &str;
    /// Whether running minutes of this kind are billed.
    fn bills_while_running(&self, kind: &str) -> bool;
}

/// A created adapters provider as `SandboxPricing`.
pub struct CreatedSandboxPricing(pub rakazo_adapters::computer_providers::CreatedProvider);

impl SandboxPricing for CreatedSandboxPricing {
    fn kind(&self) -> &str {
        self.0.kind()
    }

    fn bills_while_running(&self, kind: &str) -> bool {
        use rakazo_adapters::computers::SandboxProvider as _;
        self.0.bills_while_running(kind) == Some(true)
    }
}

/// A11: the price of one computer hour in micros.
/// Host computers and ones on the owner's own
/// connection cost the deployment nothing, as do kinds
/// the provider does not bill while running.
pub fn sandbox_hourly_cost_micros(
    sandbox: &dyn SandboxPricing,
    kind: &str,
    size: Option<&str>,
    own_connection: bool,
) -> i64 {
    if own_connection {
        return 0;
    }
    let runs_on_user_machine = rakazo_adapters::computer_providers::descriptor(kind)
        .is_some_and(|definition| definition.capabilities.runs_on_user_machine);
    if runs_on_user_machine {
        return 0;
    }
    if !sandbox.bills_while_running(kind) {
        return 0;
    }
    match size.and_then(parse_computer_size) {
        Some(size) => sandbox_size_hourly_cost_micros(size),
        None => SANDBOX_HOURLY_COST_MICROS,
    }
}

/// A12: the hour a size is shown in — the Standard
/// size price when the deployment's provider has
/// sizes, else the flat hourly cost.
pub fn sandbox_displayed_hour_micros(sandbox: &dyn SandboxPricing) -> i64 {
    let sized = rakazo_adapters::computer_providers::descriptor(sandbox.kind())
        .is_some_and(|definition| definition.capabilities.sized_usage == Some(true));
    if sized {
        sandbox_size_hourly_cost_micros(rakazo_contracts::computers::ComputerSize::Standard)
    } else {
        SANDBOX_HOURLY_COST_MICROS
    }
}

/// A12: hours left — whole hours rounded down, or
/// tenths below one hour, so time left never reads 0.
pub fn sandbox_hours_left(limit_micros: f64, used_micros: f64, hour_micros: i64) -> f64 {
    let hours = (limit_micros - used_micros).max(0.0) / hour_micros as f64;
    if hours >= 1.0 {
        hours.floor()
    } else {
        (hours * 10.0).floor() / 10.0
    }
}

/// This period's allowance and spend in micros
/// (A11's rounded sum).
pub struct SandboxAllowance {
    pub limit_micros: f64,
    pub used_micros: f64,
    pub resets_at: Option<DateTime<Utc>>,
}

pub async fn sandbox_allowance(
    pool: &PgPool,
    sandbox: &dyn SandboxPricing,
    organization_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<SandboxAllowance>, rakazo_db::billing::AccountError> {
    let Some(plan) = sandbox_allowance_plan(pool, organization_id, now).await? else {
        return Ok(None);
    };
    Ok(Some(allowance_from_plan(pool, sandbox, organization_id, &plan, now).await?))
}

async fn allowance_from_plan(
    pool: &PgPool,
    sandbox: &dyn SandboxPricing,
    organization_id: &str,
    plan: &SandboxAllowancePlan,
    now: DateTime<Utc>,
) -> Result<SandboxAllowance, rakazo_db::billing::AccountError> {
    let runs = sandbox_run_hours(pool, organization_id, plan.since, now).await?;
    let used: f64 = runs
        .iter()
        .map(|run| {
            run.hours
                * sandbox_hourly_cost_micros(
                    sandbox,
                    &run.kind,
                    run.size.as_deref(),
                    run.own_connection,
                ) as f64
        })
        .sum();
    Ok(SandboxAllowance {
        limit_micros: (plan.limit_cents as f64 * 1_000_000.0) / 100.0,
        used_micros: used.round(),
        resets_at: plan.resets_at,
    })
}

/// C1: the usage page — computers of the current space
/// by name, the rest summed into `otherHours`.
pub struct ComputerUsage {
    pub computers: Vec<UsageComputer>,
    pub other_hours: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsageComputer {
    pub id: String,
    pub scope: String,
    pub bot_name: Option<String>,
    pub hours: f64,
}

pub async fn read_computer_usage(
    pool: &PgPool,
    sandbox: &dyn SandboxPricing,
    organization_id: &str,
    space_id: &str,
    now: DateTime<Utc>,
) -> Result<ComputerUsage, rakazo_db::billing::AccountError> {
    let empty = ComputerUsage {
        computers: Vec::new(),
        other_hours: 0.0,
    };
    let Some(plan) = sandbox_allowance_plan(pool, organization_id, now).await? else {
        return Ok(empty);
    };
    let runs = sandbox_run_hours_by_computer(pool, organization_id, plan.since, now).await?;
    let unit = sandbox_displayed_hour_micros(sandbox) as f64;
    let mut hours_by_computer: std::collections::HashMap<String, f64> =
        std::collections::HashMap::new();
    for run in &runs {
        let used = run.hours
            * sandbox_hourly_cost_micros(
                sandbox,
                &run.kind,
                run.size.as_deref(),
                run.own_connection,
            ) as f64
            / unit;
        if used > 0.0 {
            *hours_by_computer.entry(run.computer_id.clone()).or_default() += used;
        }
    }
    if hours_by_computer.is_empty() {
        return Ok(empty);
    }
    let ids: Vec<&String> = hours_by_computer.keys().collect();
    let rows = sqlx::query(
        r#"SELECT c.id, c.scope, c."memberBotId",
                  (SELECT b.name FROM bots b
                    WHERE b."computerId" = c.id AND b."archivedAt" IS NULL
                    ORDER BY b."createdAt" ASC, b.id ASC LIMIT 1) AS "oldestBot",
                  (SELECT mb.name FROM bots mb WHERE mb.id = c."memberBotId") AS "memberBot"
             FROM computers c
            WHERE c.id = ANY($1) AND c."spaceId" = $2"#,
    )
    .bind(ids.iter().map(|id| id.as_str()).collect::<Vec<_>>())
    .bind(space_id)
    .fetch_all(pool)
    .await?;
    let mut computers: Vec<UsageComputer> = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: String = row.try_get("id")?;
        let hours = hours_by_computer.remove(&id).unwrap_or(0.0);
        let scope: String = row.try_get("scope")?;
        let bot_name = if scope == "team" {
            None
        } else {
            let member_bot: Option<String> = row.try_get("memberBot")?;
            let oldest_bot: Option<String> = row.try_get("oldestBot")?;
            member_bot.or(oldest_bot)
        };
        computers.push(UsageComputer {
            id,
            scope: if scope == "team" { "team".to_owned() } else { "dedicated".to_owned() },
            bot_name,
            hours,
        });
    }
    computers.sort_by(|a, b| b.hours.partial_cmp(&a.hours).unwrap_or(std::cmp::Ordering::Equal));
    let other_hours: f64 = hours_by_computer.values().sum();
    Ok(ComputerUsage {
        computers,
        other_hours,
    })
}

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;

use rakazo_db::billing::organization_for_member;

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::require_actor;

use super::{BillingPg, ServiceError};

/// The guarded usage router (C1).
pub fn router(state: BillingPg) -> Router {
    Router::new()
        .route("/rpc/billing/computerUsage", post(usage_h))
        .with_state(state)
}

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: "INTERNAL",
        message: error.to_string(),
        status: 500,
    }
}

fn forbidden() -> RpcError {
    RpcError {
        code: "FORBIDDEN",
        message: "Forbidden".to_owned(),
        status: 403,
    }
}

/// C1: owners only; off or unlimited reads empty.
async fn usage_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    let result = async {
        let actor = require_actor(&actor)?;
        let found = organization_for_member(
            state.pool(),
            actor.space_id.as_str(),
            actor.user_id.as_str(),
        )
        .await
        .map_err(|error| internal(ServiceError::from(error)))?;
        let (organization_id, is_owner) = found.ok_or_else(forbidden)?;
        if !is_owner {
            return Err(forbidden());
        }
        if !state.model_credits() || state.sandbox().is_none() {
            return Ok(json!({ "computers": [], "otherHours": 0 }));
        }
        let sandbox = state.sandbox().expect("checked above");
        let usage = read_computer_usage(
            state.pool(),
            sandbox.as_ref(),
            &organization_id,
            actor.space_id.as_str(),
            Utc::now(),
        )
        .await
        .map_err(|error| internal(ServiceError::from(error)))?;
        Ok(json!({
            "computers": usage.computers.iter().map(|computer| json!({
                "id": computer.id,
                "scope": computer.scope,
                "botName": computer.bot_name,
                "hours": computer.hours,
            })).collect::<Vec<_>>(),
            "otherHours": usage.other_hours,
        }))
    }
    .await;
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
