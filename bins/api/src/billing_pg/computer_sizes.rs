//! Computer size settings (BIL-10, C4–C9):
//! `cloudComputers/size/get` and `set` for the
//! account and space scopes. TS root:
//! `apps/api/src/billing/computer-usage.ts`
//! (`createComputerSizes`).

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use rakazo_contracts::computers::{ComputerSize, ComputerSizeSetting, SetComputerSizeInput};
use rakazo_contracts::spaces::SettingsScope;
use rakazo_db::billing::{
    AccountError, organization_for_member, read_account_computer_size, read_space_computer_size,
    save_account_computer_size, save_space_computer_size,
};

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

use super::{BillingPg, ServiceError};

/// The guarded size router (C4–C9).
pub fn router(state: BillingPg) -> Router {
    Router::new()
        .route("/rpc/cloudComputers/size/get", post(get_h))
        .route("/rpc/cloudComputers/size/set", post(set_h))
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

fn unavailable() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Computer size settings are unavailable".to_owned(),
        status: 404,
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

/// C4: sizes exist only with model credits and a
/// provider kind with `sized_usage`.
fn sizable(state: &BillingPg) -> bool {
    state.model_credits()
        && state.sandbox().is_some_and(|provider| {
            rakazo_adapters::computer_providers::descriptor(provider.kind())
                .is_some_and(|definition| definition.capabilities.sized_usage == Some(true))
        })
}

#[derive(Deserialize)]
struct SizeGetInput {
    scope: SettingsScope,
}

fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| bad_request(format!("{procedure} input is invalid: {err}")))
}

fn setting_view(
    saved_size: Option<ComputerSize>,
    size: Option<ComputerSize>,
    available: Vec<ComputerSize>,
    can_manage: bool,
) -> Value {
    serde_json::to_value(ComputerSizeSetting {
        saved_size,
        size,
        available,
        can_manage,
    })
    .expect("contracts types serialize")
}

async fn resolve(
    state: &BillingPg,
    actor: &rakazo_contracts::ids::Actor,
) -> Result<(String, bool), RpcError> {
    let found = organization_for_member(
        state.pool(),
        actor.space_id.as_str(),
        actor.user_id.as_str(),
    )
    .await
    .map_err(|error| internal(ServiceError::from(error)))?;
    found.ok_or_else(forbidden)
}

async fn get_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    respond(
        async {
            if !sizable(&state) {
                return Ok(Value::Null);
            }
            let actor = require_actor(&actor)?;
            let input = envelope_input(&body)?;
            let parsed: SizeGetInput = parse(&input, "cloudComputers.size.get")?;
            match parsed.scope {
                SettingsScope::Account => {
                    let setting = read_account_computer_size(
                        state.pool(),
                        actor.user_id.as_str(),
                        Utc::now(),
                    )
                    .await
                    .map_err(|error| internal(ServiceError::from(error)))?;
                    Ok(match setting {
                        Some(setting) => setting_view(
                            setting.saved_size,
                            setting.size,
                            setting.available,
                            true,
                        ),
                        None => Value::Null,
                    })
                }
                SettingsScope::Space => {
                    let (organization_id, is_owner) = resolve(&state, &actor).await?;
                    let setting = read_space_computer_size(
                        state.pool(),
                        &organization_id,
                        actor.space_id.as_str(),
                        Utc::now(),
                    )
                    .await
                    .map_err(|error| internal(ServiceError::from(error)))?;
                    Ok(match setting {
                        Some(setting) => setting_view(
                            setting.saved_size,
                            setting.size,
                            setting.available,
                            is_owner,
                        ),
                        None => Value::Null,
                    })
                }
            }
        }
        .await,
    )
}

/// C8: the space scope needs an owner in an
/// organization that is not being deleted (BIL-11 M1).
async fn resolve_managed(
    state: &BillingPg,
    actor: &rakazo_contracts::ids::Actor,
) -> Result<String, RpcError> {
    let (organization_id, is_owner) = resolve(state, actor).await?;
    if !is_owner {
        return Err(forbidden());
    }
    let deleting: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM spaces
                          WHERE "organizationId" = $1 AND "isDefault"
                            AND "deletingAt" IS NOT NULL)"#,
    )
    .bind(&organization_id)
    .fetch_one(state.pool())
    .await
    .map_err(|error| internal(ServiceError::from(error)))?;
    if deleting {
        return Err(RpcError {
            code: "CONFLICT",
            message: "Organization is being deleted".to_owned(),
            status: 409,
        });
    }
    Ok(organization_id)
}

fn size_save_error(error: AccountError) -> RpcError {
    match error {
        AccountError::Message(ref message) if message == "No computer to size" => RpcError {
            code: "NOT_FOUND",
            message: message.clone(),
            status: 404,
        },
        AccountError::Message(ref message) if message == "Space not found" => RpcError {
            code: "NOT_FOUND",
            message: message.clone(),
            status: 404,
        },
        AccountError::Message(message)
            if message == "Your plan does not include this computer size" =>
        {
            RpcError {
                code: "BAD_REQUEST",
                message,
                status: 400,
            }
        }
        other => internal(ServiceError::from(other)),
    }
}

async fn set_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    respond(
        async {
            if !sizable(&state) {
                return Err(unavailable());
            }
            let actor = require_actor(&actor)?;
            let input = envelope_input(&body)?;
            let parsed: SetComputerSizeInput = parse(&input, "cloudComputers.size.set")?;
            match parsed.scope {
                SettingsScope::Account => {
                    let Some(size) = parsed.size else {
                        return Err(bad_request("Choose a computer size"));
                    };
                    let organization_ids = save_account_computer_size(
                        state.pool(),
                        actor.user_id.as_str(),
                        size,
                        Utc::now(),
                    )
                    .await
                    .map_err(size_save_error)?;
                    for organization_id in &organization_ids {
                        rakazo_db::change_signals::organization(
                            state.pool(),
                            organization_id,
                            &[actor.user_id.as_str()],
                        );
                    }
                }
                SettingsScope::Space => {
                    let organization_id = resolve_managed(&state, &actor).await?;
                    save_space_computer_size(
                        state.pool(),
                        &organization_id,
                        actor.space_id.as_str(),
                        parsed.size,
                        Utc::now(),
                    )
                    .await
                    .map_err(size_save_error)?;
                    rakazo_db::change_signals::organization(state.pool(), &organization_id, &[]);
                }
            }
            Ok(json!({ "ok": true }))
        }
        .await,
    )
}
