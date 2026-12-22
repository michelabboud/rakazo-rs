//! What a member used (BIL-4): the own-rows list and
//! summary for the current space (U1-U4), then the
//! whole-spaces breakdown in one statement (B1-B10,
//! `usage_breakdown.sql`). TS roots: `content.ts`
//! (`usage.list`/`usage.summary`) and
//! `packages/db/src/billing/usage-breakdown.ts`.
//! Sums follow the null rule: a measure total is
//! `null` unless every counted row has the figure,
//! with media rows excused (tokens always, cost only
//! when unpriced) — U3/B6.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, Row};

use rakazo_contracts::billing::{
    UsageBreakdown, UsageBreakdownBot, UsageBreakdownInput, UsageBreakdownModel,
    UsageBreakdownModelOption, UsageBreakdownPoint, UsageBreakdownRoutine, UsageBreakdownTotals,
    UsageDateRange, UsageOverTimeUnit,
};
use rakazo_contracts::ids::Id;

use crate::error::Result;

const DAY_MS: i64 = 86_400_000;

/// One `usage_records` row for `usage/list` (U1):
/// every contract field, numbers nullable.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageRecordRow {
    pub id: String,
    pub bot_id: Option<String>,
    pub run_id: Option<String>,
    pub provider: String,
    pub model: String,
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
    pub usage_source: Option<String>,
    pub call_id: Option<String>,
    pub operation_id: Option<String>,
    pub operation_kind: Option<String>,
    pub parent_run_id: Option<String>,
    pub agent_id: Option<String>,
    pub created_at: String,
}

/// ISO instant with millisecond precision and `Z`
/// (TS `Date.toISOString()`), the stored clock being UTC.
fn iso_millis(at: NaiveDateTime) -> String {
    format!(
        "{}.{:03}Z",
        at.format("%Y-%m-%dT%H:%M:%S"),
        at.and_utc().timestamp_millis().rem_euclid(1000)
    )
}

/// U1: the caller's own customer rows in the space,
/// newest first, at most 100.
pub async fn list_usage(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
) -> Result<Vec<UsageRecordRow>> {
    let rows = sqlx::query(
        r#"SELECT id, "botId", "runId", provider, model,
             "inputTokens"::bigint AS "inputTokens", "outputTokens"::bigint AS "outputTokens",
             "cacheReadTokens"::bigint AS "cacheReadTokens", "cacheWriteTokens"::bigint AS "cacheWriteTokens",
             "cacheWrite1hTokens"::bigint AS "cacheWrite1hTokens", "reasoningTokens"::bigint AS "reasoningTokens",
             "totalTokens"::bigint AS "totalTokens", "costUsd",
             "costSource", "pricingVersion", "usageSource", "callId", "operationId",
             "operationKind", "parentRunId", "agentId", "createdAt"
           FROM usage_records
           WHERE "spaceId" = $1 AND "userId" = $2 AND "fundingSource" = 'customer'
           ORDER BY "createdAt" DESC, id DESC
           LIMIT 100"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| UsageRecordRow {
            id: row.get("id"),
            bot_id: row.get("botId"),
            run_id: row.get("runId"),
            provider: row.get("provider"),
            model: row.get("model"),
            input_tokens: row.get("inputTokens"),
            output_tokens: row.get("outputTokens"),
            cache_read_tokens: row.get("cacheReadTokens"),
            cache_write_tokens: row.get("cacheWriteTokens"),
            cache_write_1h_tokens: row.get("cacheWrite1hTokens"),
            reasoning_tokens: row.get("reasoningTokens"),
            total_tokens: row.get("totalTokens"),
            cost_usd: row.get("costUsd"),
            cost_source: row.get("costSource"),
            pricing_version: row.get("pricingVersion"),
            usage_source: row.get("usageSource"),
            call_id: row.get("callId"),
            operation_id: row.get("operationId"),
            operation_kind: row.get("operationKind"),
            parent_run_id: row.get("parentRunId"),
            agent_id: row.get("agentId"),
            created_at: iso_millis(row.get("createdAt")),
        })
        .collect())
}

/// One aggregate group (U3/U4): sums plus the counts
/// the completeness rule needs, media excused.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageSums {
    pub input_sum: Option<i64>,
    pub input_count: i64,
    pub output_sum: Option<i64>,
    pub output_count: i64,
    pub total_sum: Option<i64>,
    pub total_count: i64,
    pub cost_sum: Option<f64>,
    pub cost_count: i64,
    pub all_count: i64,
    pub media_all: i64,
    pub media_unpriced: i64,
}

fn sums_from_row(row: &sqlx::postgres::PgRow) -> UsageSums {
    UsageSums {
        input_sum: row.get("input_sum"),
        input_count: row.get("input_count"),
        output_sum: row.get("output_sum"),
        output_count: row.get("output_count"),
        total_sum: row.get("total_sum"),
        total_count: row.get("total_count"),
        cost_sum: row.get("cost_sum"),
        cost_count: row.get("cost_count"),
        all_count: row.get("all_count"),
        media_all: row.get("media_all"),
        media_unpriced: row.get("media_unpriced"),
    }
}

const SUMS_SELECT: &str = r#"COALESCE(SUM("inputTokens"), NULL) AS input_sum,
    COUNT("inputTokens") AS input_count,
    COALESCE(SUM("outputTokens"), NULL) AS output_sum,
    COUNT("outputTokens") AS output_count,
    COALESCE(SUM("totalTokens"), NULL) AS total_sum,
    COUNT("totalTokens") AS total_count,
    SUM("costUsd") AS cost_sum,
    COUNT("costUsd") AS cost_count,
    COUNT(*) AS all_count,
    COUNT(*) FILTER (WHERE "operationKind" IN ('image', 'video')) AS media_all,
    COUNT(*) FILTER (WHERE "operationKind" IN ('image', 'video') AND "costUsd" IS NULL) AS media_unpriced"#;

/// The summary totals group (U2/U3).
pub async fn usage_summary_sums(pool: &PgPool, space_id: &str, user_id: &str) -> Result<UsageSums> {
    let sql = format!(
        "SELECT {SUMS_SELECT} FROM usage_records \
         WHERE \"spaceId\" = $1 AND \"userId\" = $2 AND \"fundingSource\" = 'customer'"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(space_id)
        .bind(user_id)
        .fetch_one(pool)
        .await?;
    Ok(sums_from_row(&row))
}

/// One model group of the summary (U4), unsorted; the
/// handler sorts by total tokens then calls.
pub async fn usage_summary_models(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
) -> Result<Vec<(String, String, UsageSums)>> {
    let sql = format!(
        "SELECT provider, model, {SUMS_SELECT} FROM usage_records \
         WHERE \"spaceId\" = $1 AND \"userId\" = $2 AND \"fundingSource\" = 'customer' \
         GROUP BY provider, model"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(space_id)
        .bind(user_id)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            (
                row.get::<String, _>("provider"),
                row.get::<String, _>("model"),
                sums_from_row(row),
            )
        })
        .collect())
}

/// U2: distinct runs, parent standing for its children.
pub async fn usage_summary_runs(pool: &PgPool, space_id: &str, user_id: &str) -> Result<i64> {
    let runs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(DISTINCT COALESCE("parentRunId", "runId")) FROM usage_records
           WHERE "spaceId" = $1 AND "userId" = $2 AND "fundingSource" = 'customer'
             AND COALESCE("parentRunId", "runId") IS NOT NULL"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_one(pool)
    .await?;
    Ok(runs)
}

/// One measure under U3: present only when every row
/// is measured or excused; a measured-but-empty group
/// (media only) is `null`, an empty group counts 0.
fn complete_i64(sum: Option<i64>, count: i64, excused: i64, all: i64) -> Option<i64> {
    if count + excused != all {
        return None;
    }
    match sum {
        Some(value) => Some(value),
        None if all > 0 => None,
        None => Some(0),
    }
}

fn complete_f64(sum: Option<f64>, count: i64, excused: i64, all: i64) -> Option<f64> {
    if count + excused == all {
        match sum {
            Some(value) => Some(value),
            None if all > 0 => None,
            None => Some(0.0),
        }
    } else {
        None
    }
}

/// The four completed sums and the call count (U3).
pub fn complete_sums(
    sums: &UsageSums,
) -> (Option<i64>, Option<i64>, Option<i64>, Option<f64>, i64) {
    (
        complete_i64(
            sums.input_sum,
            sums.input_count,
            sums.media_all,
            sums.all_count,
        ),
        complete_i64(
            sums.output_sum,
            sums.output_count,
            sums.media_all,
            sums.all_count,
        ),
        complete_i64(
            sums.total_sum,
            sums.total_count,
            sums.media_all,
            sums.all_count,
        ),
        complete_f64(
            sums.cost_sum,
            sums.cost_count,
            sums.media_unpriced,
            sums.all_count,
        ),
        sums.all_count,
    )
}

// ---- Breakdown (B2-B10) ----

fn time_zone_for(pool_user_timezone: Option<&str>) -> jiff::tz::TimeZone {
    let name = pool_user_timezone
        .map(rakazo_core::primitives::time::valid_timezone_or_utc)
        .unwrap_or("UTC");
    jiff::tz::TimeZone::get(name).unwrap_or(jiff::tz::TimeZone::UTC)
}

async fn member_timezone(pool: &PgPool, user_id: &str) -> Result<jiff::tz::TimeZone> {
    let stored: Option<Option<String>> =
        sqlx::query_scalar(r#"SELECT timezone FROM "user" WHERE id = $1"#)
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(time_zone_for(stored.flatten().as_deref()))
}

fn local_date(at: DateTime<Utc>, tz: &jiff::tz::TimeZone) -> jiff::civil::Date {
    let timestamp = jiff::Timestamp::from_millisecond(at.timestamp_millis())
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    timestamp.to_zoned_datetime(tz.clone()).date()
}

fn date_text(date: jiff::civil::Date) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

fn day_start(date: jiff::civil::Date, tz: &jiff::tz::TimeZone) -> DateTime<Utc> {
    match date.to_zoned_datetime(tz.clone()) {
        Ok(zoned) => {
            let ms = zoned.timestamp().as_millisecond();
            DateTime::from_timestamp_millis(ms)
                .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
                .naive_utc()
                .and_utc()
        }
        Err(_) => DateTime::<Utc>::UNIX_EPOCH,
    }
}

fn shift_days(date: jiff::civil::Date, days: i64) -> jiff::civil::Date {
    date.checked_add(jiff::Span::new().days(days))
        .unwrap_or(date)
}

fn range_days(range: UsageDateRange) -> i64 {
    match range {
        UsageDateRange::Today => 1,
        UsageDateRange::SevenDays => 7,
        UsageDateRange::ThirtyDays | UsageDateRange::All => 30,
    }
}

/// Where a window of `days` starts: local midnight that
/// many days back, today included (B3; `usageWindowStart`).
pub async fn usage_window_start(pool: &PgPool, user_id: &str, days: i64) -> Result<DateTime<Utc>> {
    let tz = member_timezone(pool, user_id).await?;
    let last_day = local_date(Utc::now(), &tz);
    let first = shift_days(last_day, -(days - 1));
    Ok(day_start(first, &tz))
}

#[derive(Clone, Debug, Default)]
struct RawMeasures {
    model_calls: Option<f64>,
    input_tokens: Option<f64>,
    input_complete: Option<bool>,
    output_tokens: Option<f64>,
    output_complete: Option<bool>,
    total_tokens: Option<f64>,
    total_complete: Option<bool>,
    cost_usd: Option<f64>,
    cost_complete: Option<bool>,
}

fn measures_from(value: &Value) -> RawMeasures {
    let get = |key: &str| value.get(key);
    RawMeasures {
        model_calls: get("modelCalls").and_then(Value::as_f64),
        input_tokens: get("inputTokens").and_then(Value::as_f64),
        input_complete: get("inputComplete").and_then(Value::as_bool),
        output_tokens: get("outputTokens").and_then(Value::as_f64),
        output_complete: get("outputComplete").and_then(Value::as_bool),
        total_tokens: get("totalTokens").and_then(Value::as_f64),
        total_complete: get("totalComplete").and_then(Value::as_bool),
        cost_usd: get("costUsd").and_then(Value::as_f64),
        cost_complete: get("costComplete").and_then(Value::as_bool),
    }
}

/// `complete(value, measured, nothing)` (B6).
fn complete_value(value: Option<f64>, measured: Option<bool>, nothing: Option<f64>) -> Option<f64> {
    if measured.unwrap_or(false) {
        value.or(nothing)
    } else {
        None
    }
}

fn as_int(value: Option<f64>) -> Option<i64> {
    value.map(|number| number as i64)
}

struct TotalsView {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    total_tokens: Option<i64>,
    cost_usd: Option<f64>,
    model_calls: i64,
}

fn totals_of(row: &RawMeasures, nothing: Option<f64>) -> TotalsView {
    TotalsView {
        input_tokens: as_int(complete_value(
            row.input_tokens,
            row.input_complete,
            nothing,
        )),
        output_tokens: as_int(complete_value(
            row.output_tokens,
            row.output_complete,
            nothing,
        )),
        total_tokens: as_int(complete_value(
            row.total_tokens,
            row.total_complete,
            nothing,
        )),
        cost_usd: complete_value(row.cost_usd, row.cost_complete, nothing),
        model_calls: row.model_calls.unwrap_or(0.0) as i64,
    }
}

fn add_values(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        _ => None,
    }
}

/// The breakdown over the member's spaces (B2): one
/// statement, one snapshot. `window_days` replaces the
/// range length (the bot tool's `days`, T5).
pub async fn usage_breakdown(
    pool: &PgPool,
    user_id: &str,
    input: &UsageBreakdownInput,
    window_days: Option<i64>,
) -> Result<UsageBreakdown> {
    let space_ids: Vec<String> = if let Some(space_id) = &input.space_id {
        let member: Option<String> = sqlx::query_scalar(
            r#"SELECT "spaceId" FROM space_members WHERE "userId" = $1 AND "spaceId" = $2"#,
        )
        .bind(user_id)
        .bind(space_id.as_str())
        .fetch_optional(pool)
        .await?;
        member.into_iter().collect()
    } else {
        sqlx::query_scalar(r#"SELECT "spaceId" FROM space_members WHERE "userId" = $1"#)
            .bind(user_id)
            .fetch_all(pool)
            .await?
    };

    let tz = member_timezone(pool, user_id).await?;
    let now = Utc::now();
    let last_day = local_date(now, &tz);
    let all_range = input.range == UsageDateRange::All && window_days.is_none();

    let provider_filter = input.provider.clone();
    let model_filter = input.model.clone();
    let bot_filter = input.bot_id.clone().flatten().map(|id| id.to_string());

    let first_day = if all_range {
        let first: Option<NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT MIN("createdAt") FROM usage_records
               WHERE "spaceId" = ANY($1) AND "userId" = $2 AND "fundingSource" = 'customer'
                 AND "createdAt" <= $3
                 AND ($4::text IS NULL OR provider = $4)
                 AND ($5::text IS NULL OR model = $5)
                 AND ($6::text IS NULL OR "botId" = $6)"#,
        )
        .bind(&space_ids)
        .bind(user_id)
        .bind(now.naive_utc())
        .bind(provider_filter.as_deref())
        .bind(model_filter.as_deref())
        .bind(bot_filter.as_deref())
        .fetch_one(pool)
        .await?;
        first
            .map(|at| local_date(at.and_utc(), &tz))
            .unwrap_or(last_day)
    } else {
        let days = window_days.unwrap_or_else(|| range_days(input.range));
        shift_days(last_day, -(days - 1))
    };

    let mut days: Vec<jiff::civil::Date> = Vec::new();
    let mut cursor = first_day;
    loop {
        days.push(cursor);
        if cursor >= last_day {
            break;
        }
        cursor = shift_days(cursor, 1);
    }
    let day_starts: Vec<NaiveDateTime> = days
        .iter()
        .map(|day| day_start(*day, &tz).naive_utc())
        .collect();
    let since: Option<NaiveDateTime> = if all_range {
        None
    } else {
        day_starts.first().copied()
    };

    let row = sqlx::query(include_str!("usage_breakdown.sql"))
        .bind(&space_ids)
        .bind(user_id)
        .bind(&day_starts)
        .bind(now.naive_utc())
        .bind(provider_filter.as_deref())
        .bind(model_filter.as_deref())
        .bind(bot_filter.as_deref())
        .bind(since)
        .fetch_one(pool)
        .await?;

    let totals_raw: Value = row.try_get("totals")?;
    let models_raw: Value = row.try_get("models")?;
    let days_raw: Value = row.try_get("days")?;
    let bots_raw: Value = row.try_get("bots")?;
    let options_raw: Value = row.try_get("modelOptions")?;
    let routines_raw: Value = row.try_get("routines")?;

    // Totals (B5): no calls at all is the exact zero
    // object without the optional fields.
    let raw_totals = measures_from(&totals_raw);
    let totals = if raw_totals.model_calls.unwrap_or(0.0) == 0.0 {
        UsageBreakdownTotals {
            input_tokens: Some(0),
            output_tokens: Some(0),
            total_tokens: Some(0),
            cost_usd: Some(0.0),
            model_calls: 0,
            runs: 0,
            tokens_partial: None,
            unpriced_calls: None,
        }
    } else {
        let tokens_partial =
            !raw_totals.total_complete.unwrap_or(false) && raw_totals.total_tokens.is_some();
        let effective = RawMeasures {
            total_complete: Some(raw_totals.total_complete.unwrap_or(false) || tokens_partial),
            ..raw_totals.clone()
        };
        let view = totals_of(&effective, None);
        UsageBreakdownTotals {
            input_tokens: view.input_tokens,
            output_tokens: view.output_tokens,
            total_tokens: view.total_tokens,
            cost_usd: view.cost_usd,
            model_calls: view.model_calls,
            runs: totals_raw.get("runs").and_then(Value::as_i64).unwrap_or(0),
            tokens_partial: Some(tokens_partial),
            unpriced_calls: Some(
                totals_raw
                    .get("unpricedCalls")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            ),
        }
    };

    let models: Vec<UsageBreakdownModel> = models_raw
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let measures = measures_from(item);
                    let view = totals_of(&measures, None);
                    UsageBreakdownModel {
                        input_tokens: view.input_tokens,
                        output_tokens: view.output_tokens,
                        total_tokens: view.total_tokens,
                        cost_usd: view.cost_usd,
                        model_calls: view.model_calls,
                        provider: item
                            .get("provider")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        model: item
                            .get("model")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        cached_tokens: as_int(complete_value(
                            item.get("cachedTokens").and_then(Value::as_f64),
                            item.get("cachedComplete").and_then(Value::as_bool),
                            None,
                        )),
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let bots: Vec<UsageBreakdownBot> = bots_raw
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let measures = measures_from(item);
                    let view = totals_of(&measures, None);
                    UsageBreakdownBot {
                        id: Id::new(
                            item.get("botId")
                                .and_then(Value::as_str)
                                .unwrap_or_default(),
                        )
                        .unwrap_or_else(|_| Id::new("unknown").unwrap()),
                        name: item.get("name").and_then(Value::as_str).map(str::to_owned),
                        deleted: item
                            .get("deleted")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        runs: item.get("runs").and_then(Value::as_i64).unwrap_or(0),
                        input_tokens: view.input_tokens,
                        output_tokens: view.output_tokens,
                        total_tokens: view.total_tokens,
                        cost_usd: view.cost_usd,
                        model_calls: view.model_calls,
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let model_options: Vec<UsageBreakdownModelOption> = options_raw
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| UsageBreakdownModelOption {
                    provider: item
                        .get("provider")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    model: item
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                })
                .collect()
        })
        .unwrap_or_default();

    let routines: Vec<UsageBreakdownRoutine> = routines_raw
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let measures = measures_from(item);
                    let view = totals_of(&measures, None);
                    UsageBreakdownRoutine {
                        input_tokens: view.input_tokens,
                        output_tokens: view.output_tokens,
                        total_tokens: view.total_tokens,
                        cost_usd: view.cost_usd,
                        model_calls: view.model_calls,
                        id: item
                            .get("routineId")
                            .and_then(Value::as_str)
                            .and_then(|id| Id::new(id).ok()),
                        name: item.get("name").and_then(Value::as_str).map(str::to_owned),
                        bot_name: item
                            .get("botName")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        runs: item.get("runs").and_then(Value::as_i64).unwrap_or(0),
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    // Over time (B8): one point per day or month, quiet
    // stretches as zeros; a null inside a month nulls it.
    let span_days = days.len() as i64 - 1;
    let monthly = input.range == UsageDateRange::All && span_days * DAY_MS > 60 * DAY_MS;
    let mut points: HashMap<String, TotalsView> = HashMap::new();
    if let Some(items) = days_raw.as_array() {
        for item in items {
            let bucket = item.get("day").and_then(Value::as_i64).unwrap_or(0);
            if bucket < 1 || bucket as usize > days.len() {
                continue;
            }
            points.insert(
                date_text(days[(bucket - 1) as usize]),
                totals_of(&measures_from(item), Some(0.0)),
            );
        }
    }
    let empty_point = TotalsView {
        input_tokens: Some(0),
        output_tokens: Some(0),
        total_tokens: Some(0),
        cost_usd: Some(0.0),
        model_calls: 0,
    };
    let mut over_time: Vec<UsageBreakdownPoint> = Vec::new();
    let has_day_rows = days_raw.as_array().is_some_and(|items| !items.is_empty());
    if has_day_rows {
        for day in &days {
            let day_text = date_text(*day);
            let date = if monthly {
                format!("{}-01", &day_text[..7])
            } else {
                day_text.clone()
            };
            let point = points.get(&day_text).unwrap_or(&empty_point);
            match over_time.last_mut() {
                Some(last) if last.date == date => {
                    last.model_calls += point.model_calls;
                    last.input_tokens = match (last.input_tokens, point.input_tokens) {
                        (Some(a), Some(b)) => Some(a + b),
                        _ => None,
                    };
                    last.output_tokens = match (last.output_tokens, point.output_tokens) {
                        (Some(a), Some(b)) => Some(a + b),
                        _ => None,
                    };
                    last.total_tokens = match (last.total_tokens, point.total_tokens) {
                        (Some(a), Some(b)) => Some(a + b),
                        _ => None,
                    };
                    last.cost_usd = add_values(last.cost_usd, point.cost_usd);
                }
                _ => over_time.push(UsageBreakdownPoint {
                    input_tokens: point.input_tokens,
                    output_tokens: point.output_tokens,
                    total_tokens: point.total_tokens,
                    cost_usd: point.cost_usd,
                    model_calls: point.model_calls,
                    date,
                }),
            }
        }
    }

    Ok(UsageBreakdown {
        range: input.range,
        bots,
        model_options,
        totals,
        models,
        routines,
        over_time_unit: if monthly {
            UsageOverTimeUnit::Month
        } else {
            UsageOverTimeUnit::Day
        },
        over_time,
    })
}
