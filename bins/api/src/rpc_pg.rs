//! Common PostgreSQL RPC boundary for parsing, serialization, and safe errors.

use std::ops::RangeInclusive;

use rakazo_contracts::ids::Actor;
use rakazo_db::tenant::{Tenant, TenantError};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{app::database_unavailable, rpc::RpcError};

pub(crate) fn tenant(actor: &Actor) -> Tenant<'_> {
    Tenant {
        space_id: actor.space_id.as_str(),
        user_id: actor.user_id.as_str(),
    }
}

/// Refuse explicit null for the named top-level fields that allow omission only.
pub(crate) fn input<T: DeserializeOwned>(
    value: &Value,
    non_null_if_present: &[&str],
) -> Result<T, RpcError> {
    if non_null_if_present
        .iter()
        .any(|field| value.get(field).is_some_and(Value::is_null))
    {
        return Err(RpcError::validation_failed());
    }
    T::deserialize(value).map_err(|_| RpcError::validation_failed())
}

pub(crate) fn output(value: impl Serialize) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|_| internal_error())
}

pub(crate) fn tenant_error(procedure: &str, error: TenantError) -> RpcError {
    match error {
        TenantError::NoMembership => RpcError::unauthorized(),
        TenantError::Paused => RpcError {
            code: "SPACE_PAUSED",
            status: 403,
            message: "This space is paused".into(),
        },
        TenantError::Database(error) => storage_error(procedure, error),
    }
}

pub(crate) fn storage_error(procedure: &str, error: sqlx::Error) -> RpcError {
    if database_unavailable(&error) {
        tracing::warn!(procedure, "PostgreSQL area unavailable");
        RpcError::service_unavailable("Service Unavailable")
    } else {
        let sqlstate = error.as_database_error().and_then(|error| error.code());
        tracing::error!(
            procedure,
            sqlstate = sqlstate.as_deref(),
            "PostgreSQL area operation failed"
        );
        internal_error()
    }
}

fn internal_error() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        status: 500,
        message: "Internal server error".into(),
    }
}

/// Match String.prototype.trim for text validated by a TypeScript contract.
pub(crate) fn trim(value: &str) -> &str {
    value.trim_matches(|ch: char| ch == '\u{feff}' || (ch != '\u{85}' && ch.is_whitespace()))
}

/// Match the TypeScript string length and PostgreSQL's text representation.
pub(crate) fn validate_text(value: &str, length: RangeInclusive<usize>) -> Result<&str, RpcError> {
    if value.contains('\0') || !length.contains(&value.encode_utf16().count()) {
        return Err(RpcError::validation_failed());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::{
        auth_guard::ActorContext,
        rpc_misc2::{self, Misc2Store},
    };

    #[tokio::test]
    async fn trusted_site_rejects_nul_before_accessing_storage() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        pool.close().await;
        let repo = rakazo_db::trusted_link_sites::TrustedLinkSitesRepository::new(pool);
        let result = crate::rpc_trusted_link_sites_pg::dispatch(
            &repo,
            &rpc_misc2::fixture_actor(),
            "trust",
            &json!({"url": "https://example.com/\u{0}"}),
        )
        .await;
        let error = result.expect_err("NUL must fail validation before storage");
        assert_eq!(error.status, 400);
        assert_eq!(error.message, "Input validation failed");
    }

    #[tokio::test]
    async fn postgres_areas_fail_closed_on_unavailable_storage() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        pool.close().await;
        let app = rpc_misc2::router_pg(Arc::new(Misc2Store::new_seeded()), pool);
        let context = ActorContext {
            actor: rpc_misc2::fixture_actor(),
            session_id: None,
            space_paused: Some(false),
            user_labs: Vec::new(),
            browser_session_cookie: None,
            native_session_id: None,
        };
        for (path, input) in [
            ("/rpc/trustedLinkSites/list", Value::Null),
            (
                "/rpc/trustedLinkSites/trust",
                json!({"url": "https://example.com"}),
            ),
            (
                "/rpc/trustedLinkSites/remove",
                json!({"site": "example.com"}),
            ),
            ("/rpc/scratchpad/list", json!({"botId": "bot_chief"})),
            (
                "/rpc/scratchpad/create",
                json!({"botId": "bot_chief", "title": "Note"}),
            ),
            (
                "/rpc/scratchpad/update",
                json!({"itemId": "fixture", "status": "done"}),
            ),
            ("/rpc/scratchpad/remove", json!({"itemId": "fixture"})),
        ] {
            let request = || {
                Request::post(path)
                    .body(Body::from(json!({ "json": input }).to_string()))
                    .unwrap()
            };
            let denied = app.clone().oneshot(request()).await.unwrap();
            assert_eq!(denied.status(), StatusCode::UNAUTHORIZED, "{path}");
            let mut req = request();
            req.extensions_mut().insert(context.clone());
            let unavailable = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                unavailable.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{path}"
            );
        }
    }
}
