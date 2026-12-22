//! The bot's own usage tool (BIL-4 T1-T7): what the
//! member running this bot spent, and how their
//! routines ran, over the last `days` days. TS roots:
//! `read-usage.ts` + `read-usage.tool-definition.ts`
//! (arguments and refusals), `routine-run-health.ts`
//! (through the db read). Read-only: it changes
//! nothing, and only in a conversation with the owner.

use std::sync::Arc;

use serde_json::{Value, json};

use rakazo_contracts::billing::{UsageBreakdown, UsageBreakdownInput, UsageDateRange};
use rakazo_contracts::ids::Id;
use rakazo_db::billing::routine_run_health::{RoutineRunHealth, read_routine_run_health};
use rakazo_db::billing::usage_reads::{usage_breakdown, usage_window_start};

use super::context::{RunSource, RunToolContext};
use super::registry::{ToolRegistrar, ToolSpec};
use super::reply::{ToolCall, ToolError, ToolReply};

const TOP: usize = 5;
const ROUTINES: i64 = 20;

const ARGS_ERROR: &str = "Pass days from 1 to 30 and an optional bot_id.";
const OUTSIDE_ERROR: &str = "Usage is available only in a conversation with the owner.";
const DESCRIPTION: &str = "Read the user's own model usage and routine runs, to say what is using the most and where it is wasted: totals, each day, top models and bots, and each routine's runs, failures and slowest run. Defaults to this bot and the last 7 days. A null cost is unknown, not zero. Read-only: it changes nothing.";

/// `readUsageArgs` (T1): `days` an integer 1-30
/// (default 7), `bot_id` trimmed to 1-128 chars.
/// Anything else is the one args error.
pub(crate) fn parse_read_usage_args(args: &Value) -> Option<(i64, Option<String>)> {
    let object = args.as_object()?;
    let days = match object.get("days") {
        None => 7,
        Some(Value::Number(number)) => {
            let value = number.as_f64()?;
            if value.fract() != 0.0 || !(1.0..=30.0).contains(&value) {
                return None;
            }
            value as i64
        }
        Some(_) => return None,
    };
    let bot_id = match object.get("bot_id") {
        None => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 128 {
                return None;
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return None,
    };
    Some((days, bot_id))
}

/// `readUsageRefusal` (T2).
pub(crate) fn read_usage_refusal(
    owner_started: bool,
    messaging_channel_run: bool,
    own_chat: bool,
    received_outside_message: bool,
) -> Option<&'static str> {
    if !owner_started || messaging_channel_run || !own_chat || received_outside_message {
        Some(OUTSIDE_ERROR)
    } else {
        None
    }
}

/// Whether only the member running this sees its
/// replies, and they asked (T3): no group; the thread's
/// private member is the run's user, or the thread has
/// no member and the bot belongs to the user. A routine
/// run also needs a routine written by that user.
async fn is_own_usage_chat(ctx: &RunToolContext) -> bool {
    let run = &ctx.run;
    if run.group_id.is_some() {
        return false;
    }
    let member_ok = match &run.private_member_id {
        Some(member) => member == &run.user_id,
        None => run.bot_owner_id == run.user_id,
    };
    if !member_ok {
        return false;
    }
    if run.trigger != "routine" {
        return true;
    }
    let Some(routine_id) = &run.routine_id else {
        return false;
    };
    let author: Option<String> =
        sqlx::query_scalar(r#"SELECT "userId" FROM routines WHERE id = $1"#)
            .bind(routine_id)
            .fetch_optional(&ctx.deps.pool)
            .await
            .ok()
            .flatten();
    author.as_deref() == Some(run.user_id.as_str())
}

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

fn by_cost(a: Option<f64>, b: Option<f64>) -> std::cmp::Ordering {
    match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(x), Some(y)) => y.partial_cmp(&x).unwrap_or(std::cmp::Ordering::Equal),
    }
}

/// `usageView` + `routineViews` (T6): the answer in
/// TS field order and rounding.
pub(crate) fn usage_view(
    days: i64,
    bot_id: &str,
    usage: &UsageBreakdown,
    health: &[RoutineRunHealth],
    health_complete: bool,
) -> Value {
    let totals = &usage.totals;
    let mut totals_value = json!({
        "runs": totals.runs,
        "calls": totals.model_calls,
        "input_tokens": opt_int(totals.input_tokens),
        "output_tokens": opt_int(totals.output_tokens),
    });
    if totals.tokens_partial == Some(true) {
        totals_value["tokens_partial"] = json!(true);
    }
    totals_value["cost_usd"] = cost_value(totals.cost_usd);
    totals_value["unpriced_calls"] = json!(totals.unpriced_calls.unwrap_or(0));

    let model_view =
        |provider: &str, model: &str, calls: i64, total: Option<i64>, cost: Option<f64>| {
            json!({
                "provider": provider,
                "model": model,
                "calls": calls,
                "total_tokens": opt_int(total),
                "cost_usd": cost_value(cost),
            })
        };
    let mut by_calls: Vec<_> = usage.models.iter().collect();
    by_calls.sort_by_key(|row| std::cmp::Reverse(row.model_calls));
    let top_by_calls: Vec<Value> = by_calls
        .iter()
        .take(TOP)
        .map(|row| {
            model_view(
                &row.provider,
                &row.model,
                row.model_calls,
                row.total_tokens,
                row.cost_usd,
            )
        })
        .collect();
    let mut by_cost_rows: Vec<_> = usage.models.iter().collect();
    by_cost_rows.sort_by(|a, b| by_cost(a.cost_usd, b.cost_usd));
    let top_by_cost: Vec<Value> = by_cost_rows
        .iter()
        .take(TOP)
        .map(|row| {
            model_view(
                &row.provider,
                &row.model,
                row.model_calls,
                row.total_tokens,
                row.cost_usd,
            )
        })
        .collect();
    let mut bot_rows: Vec<_> = usage.bots.iter().collect();
    bot_rows.sort_by(|a, b| by_cost(a.cost_usd, b.cost_usd));
    let top_bots: Vec<Value> = bot_rows
        .iter()
        .take(TOP)
        .map(|row| {
            let mut entry = json!({
                "bot_id": row.id.as_str(),
                "name": row.name,
            });
            if row.deleted {
                entry["deleted"] = json!(true);
            }
            entry["calls"] = json!(row.model_calls);
            entry["cost_usd"] = cost_value(row.cost_usd);
            entry
        })
        .collect();

    // Routine views (T6): every routine either source
    // knows; spend without a health row still shows.
    let spend: std::collections::HashMap<String, Option<f64>> = usage
        .routines
        .iter()
        .filter_map(|routine| {
            routine
                .id
                .as_ref()
                .map(|id| (id.as_str().to_owned(), routine.cost_usd))
        })
        .collect();
    let mut routine_views: Vec<Value> = Vec::new();
    let mut shown: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for routine in health {
        shown.insert(routine.routine_id.as_str());
        let cost = if spend.contains_key(&routine.routine_id) {
            spend.get(&routine.routine_id).copied().flatten()
        } else {
            Some(0.0)
        };
        routine_views.push(json!({
            "name": routine.name,
            "runs": routine.runs,
            "failures": routine.failures,
            "slowest_run_seconds": match routine.slowest_ms {
                Some(ms) => json!((ms / 1000.0).round() as i64),
                None => Value::Null,
            },
            "cost_usd": cost_value(cost),
        }));
    }
    for routine in &usage.routines {
        let Some(id) = &routine.id else { continue };
        if shown.contains(id.as_str()) {
            continue;
        }
        routine_views.push(json!({
            "name": routine.name,
            "runs": 0,
            "failures": 0,
            "slowest_run_seconds": Value::Null,
            "cost_usd": cost_value(routine.cost_usd),
        }));
    }
    let view_count = routine_views.len();
    routine_views.truncate(ROUTINES as usize);

    json!({
        "days": days,
        "bot_id": bot_id,
        "totals": totals_value,
        "daily": usage.over_time.iter().map(|point| json!({
            "date": point.date,
            "calls": point.model_calls,
            "total_tokens": opt_int(point.total_tokens),
            "cost_usd": cost_value(point.cost_usd),
        })).collect::<Vec<_>>(),
        "top_models_by_calls": top_by_calls,
        "top_models_by_cost": top_by_cost,
        "top_bots_by_cost": top_bots,
        "routines": routine_views,
        "routines_complete": health_complete && view_count <= ROUTINES as usize,
    })
}

async fn read_usage_handler(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    let Some((days, bot_arg)) = parse_read_usage_args(&call.args) else {
        return Ok(ToolReply::new(json!({ "error": ARGS_ERROR })));
    };
    let facts = ctx.facts();
    let owner_started = facts
        .as_ref()
        .map(|facts| facts.owner_started)
        .unwrap_or_else(|| ctx.source.owner_started());
    let messaging_channel = matches!(ctx.source, RunSource::Outside | RunSource::BackgroundHelper)
        || facts
            .as_ref()
            .is_some_and(|facts| facts.external || facts.helper_started);
    let own_chat = is_own_usage_chat(&ctx).await;
    let received_outside = ctx
        .trust()
        .received_outside_message()
        .await
        .map_err(|_| ToolError::Storage)?;
    if let Some(refused) =
        read_usage_refusal(owner_started, messaging_channel, own_chat, received_outside)
    {
        return Ok(ToolReply::new(json!({ "error": refused })));
    }

    // Membership-checked read transaction first (the
    // plan's open point); the reads themselves run on
    // the pool with explicit member conditions.
    let _read_guard = ctx.begin_read().await?;

    let run = &ctx.run;
    let mut bot_id = run.bot_id.clone();
    if let Some(target) = &bot_arg
        && target != &run.bot_id
    {
        let found: Vec<String> = sqlx::query_scalar(
            r#"SELECT id FROM bots
               WHERE "spaceId" = $1 AND "archivedAt" IS NULL AND id = $2
               LIMIT 2"#,
        )
        .bind(&run.space_id)
        .bind(target)
        .fetch_all(&ctx.deps.pool)
        .await
        .map_err(|_| ToolError::Storage)?;
        if found.len() > 1 {
            return Ok(ToolReply::new(json!({
                "error": format!("More than one bot is named \"{target}\". Pass bot_id instead.")
            })));
        }
        if found.is_empty() {
            return Ok(ToolReply::new(json!({
                "error": format!("No bot with id \"{target}\". Call list_fleet for ids.")
            })));
        }
        bot_id = found[0].clone();
    }

    let input = UsageBreakdownInput {
        space_id: Id::new(run.space_id.clone()).ok(),
        bot_id: Some(Id::new(bot_id.clone()).ok()),
        provider: None,
        model: None,
        range: UsageDateRange::ThirtyDays,
    };
    let usage = usage_breakdown(&ctx.deps.pool, &run.user_id, &input, Some(days))
        .await
        .map_err(|_| ToolError::Storage)?;
    let since = usage_window_start(&ctx.deps.pool, &run.user_id, days)
        .await
        .map_err(|_| ToolError::Storage)?;
    let (health, complete) = read_routine_run_health(
        &ctx.deps.pool,
        &run.user_id,
        &run.space_id,
        Some(&bot_id),
        since,
        ROUTINES,
    )
    .await
    .map_err(|_| ToolError::Storage)?;

    Ok(ToolReply::new(usage_view(
        days, &bot_id, &usage, &health, complete,
    )))
}

/// Register `read_usage`: read-only, parallel, no
/// prepare or recover (T1 open point); offered in
/// every run, refused inside the handler (T2/T3).
pub fn register(registrar: &mut ToolRegistrar, _deps: &super::context::ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::read_only(
            "read_usage",
            DESCRIPTION,
            Arc::new(|ctx, call| Box::pin(read_usage_handler(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "days": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 30,
                    "default": 7,
                    "description": "How many days back to read, today included."
                },
                "bot_id": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 128,
                    "description": "Another bot in this Space"
                }
            },
            "additionalProperties": false,
        });
        spec
    });
}
