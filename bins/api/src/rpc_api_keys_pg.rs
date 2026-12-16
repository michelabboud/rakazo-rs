//! Personal API keys on Postgres (ACC-4): create, list, revoke and
//! the settings page. The security events for create and revoke
//! come from the call-events middleware's audit table (ACC-1);
//! this module writes none itself.
//! TS sources: apps/api/src/bot-access/api-key-routes.ts (apiKeys.*),
//! apps/api/src/auth/identity-confirmation.ts (the create gate),
//! apps/api/src/env.ts (`MAX_API_KEYS_PER_ACCOUNT`).

use serde::Deserialize;
use serde_json::{Value, json};

use rakazo_db::ApiKeyRepository;

use crate::rpc::RpcError;
use crate::rpc_account::{
    AccountStore, CreatedApiKeyDto, api_key_session_error, api_key_storage_error, conflict,
};
use crate::rpc_account_pg::{AccountPg, Call, preferences_changed};

/// TS `API_KEYS_PAGE_PATH` (contracts bot-access.ts).
const API_KEYS_PAGE_PATH: &str = "/account/api-keys";

/// TS fallback when `MAX_API_KEYS_PER_ACCOUNT` is unset
/// (api-key-routes.ts).
const DEFAULT_MAX_API_KEYS_PER_ACCOUNT: i64 = 50;

/// The per-account key cap (K3): blank keeps the fallback, digits
/// only, from 1 to 2147483647 — the TS `positiveIntFromEnv` rule.
pub(crate) fn parse_max_api_keys(raw: Option<&str>) -> Result<i64, String> {
    let raw = raw.map(str::trim).filter(|value| !value.is_empty());
    let Some(raw) = raw else {
        return Ok(DEFAULT_MAX_API_KEYS_PER_ACCOUNT);
    };
    let digits_only = raw.bytes().all(|byte| byte.is_ascii_digit());
    let parsed: i64 = raw.parse().unwrap_or(0);
    if !digits_only || !(1..=2_147_483_647).contains(&parsed) {
        return Err("MAX_API_KEYS_PER_ACCOUNT must be an integer from 1 to 2147483647".into());
    }
    Ok(parsed)
}

/// Read the cap once at startup (called from `AccountPg::new`); a
/// bad value refuses the start, like the TS env parse.
pub(crate) fn max_api_keys_from_env() -> i64 {
    let raw = std::env::var("MAX_API_KEYS_PER_ACCOUNT").ok();
    match parse_max_api_keys(raw.as_deref()) {
        Ok(limit) => limit,
        Err(message) => panic!("{message}"),
    }
}

fn storage_error() -> RpcError {
    api_key_storage_error()
}

/// The signed-in session id; an API-key call carries none (401).
fn session_id<'a>(call: &Call<'a>) -> Result<&'a str, RpcError> {
    call.context
        .session_id
        .as_deref()
        .ok_or_else(RpcError::unauthorized)
}

fn identity_required() -> RpcError {
    RpcError {
        code: "IDENTITY_CONFIRMATION_REQUIRED",
        message: "Confirm it's you".into(),
        status: 403,
    }
}

/// `apiKeys/create` (K1-K5): name first, then this session's recent
/// identity confirmation (read on the pool before any transaction),
/// then count and insert under the locked user row so two creates
/// at the limit cannot both pass. The preferences signal goes out
/// after the commit.
pub(crate) async fn create(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let user_id = call.context.actor.user_id.as_str();
    let session_id = session_id(call)?;
    let name = AccountStore::api_key_name(call.input)?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    let confirmed = pg
        .auth
        .has_recent_identity_confirmation(session_id, user_id, now_ms)
        .await
        .map_err(|_| storage_error())?;
    if !confirmed {
        return Err(identity_required());
    }
    let auth = pg.auth.pg_backend().ok_or_else(storage_error)?;
    let mut tx = pg
        .pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await
        .map_err(|_| storage_error())?;
    auth.lock_session_owner(&mut tx, user_id, session_id, crate::auth_routes::now_unix)
        .await
        .map_err(api_key_session_error)?;
    let mine: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM api_keys WHERE "referenceId" = $1"#)
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| storage_error())?;
    if mine >= pg.api_key_limit {
        return Err(conflict("Delete a key before adding another"));
    }
    let created = AccountStore::mint_api_key(user_id, &name).map_err(RpcError::bad_request)?;
    let record = ApiKeyRepository::create_on(&mut *tx, &created.record)
        .await
        .map_err(|_| storage_error())?;
    let output = serde_json::to_value(CreatedApiKeyDto {
        key_row: AccountStore::api_key_dto(&record),
        key: created.plaintext,
    })
    .map_err(|_| storage_error())?;
    tx.commit().await.map_err(|_| storage_error())?;
    preferences_changed(pg, user_id);
    Ok(output)
}

/// `apiKeys/list` (K8): the caller's keys, newest first, never the
/// key or its hash.
pub(crate) async fn list(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let user_id = call.context.actor.user_id.as_str();
    let rows = ApiKeyRepository::new(pg.pool.clone())
        .list_for_reference(user_id)
        .await
        .map_err(|_| storage_error())?;
    Ok(json!(
        rows.iter()
            .map(AccountStore::api_key_dto)
            .collect::<Vec<_>>()
    ))
}

#[derive(Deserialize)]
struct RevokeInput {
    id: String,
}

/// `apiKeys/revoke` (K5, K7): one delete scoped to the caller; an
/// id that is not one of the caller's keys is a 404. The
/// preferences signal goes out after a successful revoke.
pub(crate) async fn revoke(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let user_id = call.context.actor.user_id.as_str();
    let parsed: RevokeInput = serde_json::from_value(call.input.clone())
        .map_err(|err| RpcError::bad_request(format!("apiKeys.revoke input is invalid: {err}")))?;
    let removed = ApiKeyRepository::new(pg.pool.clone())
        .delete(&parsed.id, user_id)
        .await
        .map_err(|_| storage_error())?;
    if !removed {
        return Err(RpcError {
            code: "NOT_FOUND",
            message: "Not Found".into(),
            status: 404,
        });
    }
    preferences_changed(pg, user_id);
    Ok(json!({ "ok": true }))
}

/// `new URL(API_KEYS_PAGE_PATH, webOrigin).href`: an absolute path
/// replaces any path on the origin.
fn page_url(web_origin: &str) -> String {
    let origin = web_origin.trim_end_matches('/');
    let Some(scheme_end) = origin.find("://") else {
        return format!("{origin}{API_KEYS_PAGE_PATH}");
    };
    let authority_start = scheme_end + 3;
    match origin[authority_start..].find('/') {
        Some(relative) => {
            format!(
                "{}{API_KEYS_PAGE_PATH}",
                &origin[..authority_start + relative]
            )
        }
        None => format!("{origin}{API_KEYS_PAGE_PATH}"),
    }
}

/// `apiKeys/settingsPage` (K6).
pub(crate) async fn settings_page(pg: &AccountPg, _call: &Call<'_>) -> Result<Value, RpcError> {
    Ok(json!({ "url": page_url(&pg.web_origin) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_api_keys_parse_matches_ts() {
        assert_eq!(parse_max_api_keys(None), Ok(50));
        assert_eq!(parse_max_api_keys(Some("")), Ok(50));
        assert_eq!(parse_max_api_keys(Some("   ")), Ok(50));
        assert_eq!(parse_max_api_keys(Some("2")), Ok(2));
        assert_eq!(parse_max_api_keys(Some(" 7 ")), Ok(7));
        assert_eq!(parse_max_api_keys(Some("2147483647")), Ok(2_147_483_647));
        for bad in [
            "0",
            "abc",
            "-1",
            "1.5",
            "2147483648",
            "99999999999999999999999",
        ] {
            assert_eq!(
                parse_max_api_keys(Some(bad)),
                Err("MAX_API_KEYS_PER_ACCOUNT must be an integer from 1 to 2147483647".into()),
                "{bad}"
            );
        }
    }

    #[test]
    fn page_url_resolves_against_origin() {
        assert_eq!(
            page_url("https://example.test"),
            "https://example.test/account/api-keys"
        );
        assert_eq!(
            page_url("https://example.test/"),
            "https://example.test/account/api-keys"
        );
        assert_eq!(
            page_url("https://example.test/app"),
            "https://example.test/account/api-keys"
        );
        assert_eq!(
            page_url("http://127.0.0.1:5173"),
            "http://127.0.0.1:5173/account/api-keys"
        );
    }
}
