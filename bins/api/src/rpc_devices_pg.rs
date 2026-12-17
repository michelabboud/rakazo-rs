//! The paired-phone procedures on Postgres (ACC-16):
//! `devices/phone`, `devices/grant`, `devices/claim`,
//! `devices/result`. A refused phone gets an answer, not an
//! error: the app reads an error as a lost sign-in.
//! TS sources: apps/api/src/routes/devices.ts,
//! packages/adapters/src/devices/registry/paired-phones.ts.

use serde_json::Value;

use rakazo_contracts::devices::{
    DeviceGrantInput, DevicePhone, DeviceResultInput, DeviceTokenInput, DeviceWork,
};
use rakazo_db::device_invocations;

use crate::rpc::RpcError;
use crate::rpc_account_pg::{AccountPg, Call};

fn storage_error() -> RpcError {
    RpcError::service_unavailable("storage unavailable")
}

fn bad_input(procedure: &str, detail: &str) -> RpcError {
    RpcError::bad_request(format!("{procedure} input is invalid: {detail}"))
}

fn procedure_input<T: serde::de::DeserializeOwned>(
    call: &Call<'_>,
    procedure: &str,
) -> Result<T, RpcError> {
    serde_json::from_value(call.input.clone())
        .map_err(|error| bad_input(procedure, &error.to_string()))
}

fn check_token(token: &str, procedure: &str) -> Result<(), RpcError> {
    if token.is_empty() || token.chars().count() > 256 {
        return Err(bad_input(procedure, "deviceToken"));
    }
    Ok(())
}

fn phone_json(state: &DevicePhone) -> Value {
    serde_json::to_value(state).unwrap_or(Value::Null)
}

/// `devices/phone` (D1, D2): the state of the phone the
/// credential names under this sign-in.
pub(crate) async fn phone_procedure(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let input: DeviceTokenInput = procedure_input(call, "devices.phone")?;
    check_token(&input.device_token, "devices.phone")?;
    let actor = &call.context.actor;
    let phone = device_invocations::phone(
        &pg.pool,
        &input.device_token,
        actor.user_id.as_str(),
        call.context.session_id.as_deref(),
    )
    .await
    .map_err(|_| storage_error())?;
    let state = device_invocations::phone_state(&pg.pool, phone.as_ref())
        .await
        .map_err(|_| storage_error())?;
    Ok(phone_json(&state))
}

/// `devices/grant` (D3): grant or revoke one action on the phone.
pub(crate) async fn grant_procedure(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let input: DeviceGrantInput = procedure_input(call, "devices.grant")?;
    check_token(&input.device_token, "devices.grant")?;
    let actor = &call.context.actor;
    let phone = device_invocations::phone(
        &pg.pool,
        &input.device_token,
        actor.user_id.as_str(),
        call.context.session_id.as_deref(),
    )
    .await
    .map_err(|_| storage_error())?;
    let state = device_invocations::set_grant(
        &pg.pool,
        call.caller,
        phone.as_ref(),
        input.action,
        input.granted,
    )
    .await
    .map_err(|_| storage_error())?;
    Ok(phone_json(&state))
}

/// `devices/claim` (W1, W2): the phone's waiting work.
pub(crate) async fn claim_procedure(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let input: DeviceTokenInput = procedure_input(call, "devices.claim")?;
    check_token(&input.device_token, "devices.claim")?;
    let actor = &call.context.actor;
    let phone = device_invocations::phone(
        &pg.pool,
        &input.device_token,
        actor.user_id.as_str(),
        call.context.session_id.as_deref(),
    )
    .await
    .map_err(|_| storage_error())?;
    let work: Vec<DeviceWork> = match phone.as_ref() {
        Some(phone) => device_invocations::claim(&pg.pool, phone)
            .await
            .map_err(|_| storage_error())?,
        None => Vec::new(),
    };
    Ok(serde_json::json!({ "work": work }))
}

/// `devices/result` (W3, W4): the phone's answer to claimed work.
pub(crate) async fn result_procedure(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let input: DeviceResultInput = procedure_input(call, "devices.result")?;
    check_token(&input.device_token, "devices.result")?;
    if input.invocation_id.is_empty() || input.invocation_id.chars().count() > 64 {
        return Err(bad_input("devices.result", "invocationId"));
    }
    let actor = &call.context.actor;
    let phone = device_invocations::phone(
        &pg.pool,
        &input.device_token,
        actor.user_id.as_str(),
        call.context.session_id.as_deref(),
    )
    .await
    .map_err(|_| storage_error())?;
    let accepted = match phone.as_ref() {
        Some(phone) => {
            device_invocations::submit(&pg.pool, phone, &input.invocation_id, &input.result)
                .await
                .map_err(|_| storage_error())?
        }
        None => false,
    };
    Ok(serde_json::json!({ "accepted": accepted }))
}
