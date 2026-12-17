//! Search in a space on Postgres (ACC-11): `search/query`.
//! TS source: apps/api/src/routes/content.ts (`search.query`),
//! apps/api/src/content/search.ts.

use serde_json::{Value, json};

use rakazo_contracts::threads_search::SEARCH_QUERY_MAX_LENGTH;
use rakazo_db::space_search::{self, SearchError};

use crate::rpc::RpcError;
use crate::rpc_account_pg::{AccountPg, Call};
use crate::rpc_space_settings_pg::tenant_error;

type Result<T> = std::result::Result<T, RpcError>;

fn storage_error() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Search storage failed".into(),
        status: 500,
    }
}

fn search_error(error: SearchError) -> RpcError {
    match error {
        SearchError::Tenant(tenant) => tenant_error(&tenant),
        // A row that cannot be opened fails the whole search (the
        // TS key-ring refusal), with one log line naming it.
        SearchError::Unreadable(message_id) => {
            tracing::warn!(
                message_id = %message_id,
                "search candidate message could not be opened"
            );
            storage_error()
        }
        SearchError::Storage(detail) => {
            tracing::warn!(error = %detail, "space search storage failed");
            storage_error()
        }
    }
}

/// `search/query` (Q1): the query is validated on its raw UTF-16
/// length, then the db layer trims and matches.
pub(crate) async fn query(pg: &AccountPg, call: &Call<'_>) -> Result<Value> {
    let q = call.input.get("q").and_then(Value::as_str).ok_or_else(|| {
        RpcError::bad_request("search.query input is invalid: missing q".to_string())
    })?;
    if q.encode_utf16().count() > SEARCH_QUERY_MAX_LENGTH {
        return Err(RpcError::bad_request("q is too long".to_string()));
    }
    let hits = space_search::query(&pg.pool, pg.keys.as_deref(), &call.context.actor, q)
        .await
        .map_err(search_error)?;
    Ok(json!({ "hits": hits }))
}
