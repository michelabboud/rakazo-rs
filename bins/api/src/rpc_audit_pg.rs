//! `audit/events` on Postgres (ACC-2): the signed-in guard has
//! already resolved the actor; access and one page read run in one
//! system-context transaction.
//! TS source: apps/api/src/routes/account.ts (audit.events),
//! packages/db/src/account/audit-events.ts (`auditLogAccess`,
//! `listAuditEvents`), packages/contracts/src/account/audit-events.ts
//! (Q1 input rules).

use chrono::{DateTime, NaiveDateTime};
use serde_json::Value;
use sqlx::PgPool;

use rakazo_db::audit_log::{AuditFilter, access, list};
use rakazo_db::system_tx::{Isolation, begin};

use crate::rpc::RpcError;
use crate::rpc_account_pg::{AccountPg, Call};

fn bad_input(field: &str) -> RpcError {
    RpcError::bad_request(format!("audit.events input is invalid: {field}"))
}

fn storage_error() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Account storage failed".into(),
        status: 500,
    }
}

pub(crate) fn forbidden() -> RpcError {
    RpcError {
        code: "FORBIDDEN",
        message: "Forbidden".into(),
        status: 403,
    }
}

/// The parsed filter plus the raw `from`/`to` spellings (the export
/// event records the filter as asked, Q1/X4).
pub(crate) struct ParsedFilter {
    pub filter: AuditFilter,
    pub from_raw: Option<String>,
    pub to_raw: Option<String>,
}

fn text_field(
    object: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<Option<String>, RpcError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            if text.chars().count() > 128 || text.contains('\0') {
                Err(bad_input(field))
            } else {
                Ok(Some(text.clone()))
            }
        }
        Some(_) => Err(bad_input(field)),
    }
}

/// An ISO date-time with an offset (Q1): a bare date, a naive time
/// and anything unparseable are validation failures.
pub(crate) fn parse_offset_datetime(field: &str, text: &str) -> Result<NaiveDateTime, RpcError> {
    let Some((_, time)) = text.split_once('T') else {
        return Err(bad_input(field));
    };
    let has_offset =
        text.ends_with('Z') || text.ends_with('z') || time.contains('+') || time.contains('-');
    if !has_offset {
        return Err(bad_input(field));
    }
    DateTime::parse_from_rfc3339(text)
        .map(|parsed| parsed.naive_utc())
        .map_err(|_| bad_input(field))
}

fn datetime_field(
    object: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<Option<(NaiveDateTime, String)>, RpcError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let parsed = parse_offset_datetime(field, text)?;
            Ok(Some((parsed, text.clone())))
        }
        Some(_) => Err(bad_input(field)),
    }
}

/// Validate the five filter fields of Q1 over a JSON object (the
/// export route passes its query parameters in the same shape).
pub(crate) fn parse_filter(
    object: &serde_json::Map<String, Value>,
) -> Result<ParsedFilter, RpcError> {
    let (from, from_raw) = match datetime_field(object, "from")? {
        Some((parsed, raw)) => (Some(parsed), Some(raw)),
        None => (None, None),
    };
    let (to, to_raw) = match datetime_field(object, "to")? {
        Some((parsed, raw)) => (Some(parsed), Some(raw)),
        None => (None, None),
    };
    Ok(ParsedFilter {
        filter: AuditFilter {
            from,
            to,
            space_id: text_field(object, "spaceId")?,
            actor_id: text_field(object, "actorId")?,
            action: text_field(object, "action")?,
        },
        from_raw,
        to_raw,
    })
}

fn parse_limit(object: &serde_json::Map<String, Value>) -> Result<i64, RpcError> {
    match object.get("limit") {
        None => Ok(100),
        Some(Value::Number(number)) => {
            let value = number.as_i64().or_else(|| {
                number
                    .as_f64()
                    .filter(|v| v.fract() == 0.0)
                    .map(|v| v as i64)
            });
            match value.filter(|v| (1..=500).contains(v)) {
                Some(limit) => Ok(limit),
                None => Err(bad_input("limit")),
            }
        }
        Some(_) => Err(bad_input("limit")),
    }
}

/// Open the system read every audit page runs in (one per page).
pub(crate) async fn read_tx(
    pool: &PgPool,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, RpcError> {
    begin(pool, "read the audit log", Isolation::ReadCommitted)
        .await
        .map_err(|error| {
            tracing::error!("audit log read failed: {error}");
            storage_error()
        })
}

/// `audit/events` (Q1-Q9): validate, resolve access from the
/// actor's space, scope, then one page.
pub(crate) async fn events(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let object = call.input.as_object().ok_or_else(|| bad_input("input"))?;
    let parsed = parse_filter(object)?;
    let cursor = text_field(object, "cursor")?;
    let limit = parse_limit(object)?;
    let mut tx = read_tx(&pg.pool).await?;
    let access = access(
        &mut tx,
        call.context.actor.user_id.as_str(),
        call.context.actor.space_id.as_str(),
    )
    .await
    .map_err(|error| {
        tracing::error!("audit log access failed: {error}");
        storage_error()
    })?;
    let Some(access) = access else {
        return Err(forbidden());
    };
    let filter = parsed.filter.scoped(&access);
    let page = list(
        &mut tx,
        &access.organization_id,
        &filter,
        cursor.as_deref(),
        limit,
    )
    .await
    .map_err(|error| {
        tracing::error!("audit log list failed: {error}");
        storage_error()
    })?;
    tx.commit().await.map_err(|error| {
        tracing::error!("audit log read commit failed: {error}");
        storage_error()
    })?;
    serde_json::to_value(page).map_err(|_| storage_error())
}
