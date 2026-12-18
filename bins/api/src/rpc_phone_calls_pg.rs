//! `phoneCalls/transcript|end|say` over Postgres (MTG-16):
//! the caller's own call in their space, else nothing —
//! other people of the space, also its owner, see nothing.
//! Without telephony the three answer 404 "Phone calls are
//! unavailable." (H27). TS source:
//! `apps/api/src/phone-calls/phone-call-routes.ts`.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

use rakazo_contracts::ids::Actor;
use rakazo_db::phone_call_service::{PhoneCallActor, PhoneCallError};

use crate::auth_guard::ActorContext;
use crate::phone_call_http::PhoneCallPgState;
use crate::rpc::RpcError;

const UNAVAILABLE: &str = "Phone calls are unavailable.";

/// The three phone-call procedures over the shared state.
pub fn router(state: PhoneCallPgState) -> Router {
    Router::new()
        .route("/rpc/phoneCalls/transcript", post(transcript_h))
        .route("/rpc/phoneCalls/end", post(end_h))
        .route("/rpc/phoneCalls/say", post(say_h))
        .with_state(state)
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

fn not_found(message: &str) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.to_owned(),
        status: 404,
    }
}

fn internal() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Internal server error".to_owned(),
        status: 500,
    }
}

fn service_error(error: PhoneCallError) -> RpcError {
    match error {
        PhoneCallError::NotFound => not_found("That call was not found."),
        PhoneCallError::ConflictEnded => RpcError::conflict("The call has ended."),
        PhoneCallError::ConflictFull => {
            RpcError::conflict("The call has ended or its transcript is full.")
        }
        PhoneCallError::Provider(text) => RpcError::service_unavailable(text),
        PhoneCallError::Storage(error) => {
            tracing::warn!(error = %error, "phone call storage failed");
            internal()
        }
    }
}

fn input_of(body: &Bytes) -> Result<Value, RpcError> {
    if body.is_empty() {
        return Ok(Value::Null);
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(value) => Ok(value.get("json").cloned().unwrap_or(value)),
        Err(_) => Err(RpcError::validation_failed()),
    }
}

fn call_id_of(input: &Value) -> Result<String, RpcError> {
    input
        .get("callId")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(RpcError::validation_failed)
}

fn actor_of(actor: &Option<Extension<ActorContext>>) -> Result<PhoneCallActor, RpcError> {
    let actor: &Actor = &actor.as_ref().ok_or_else(RpcError::unauthorized)?.0.actor;
    Ok(PhoneCallActor {
        user_id: actor.user_id.to_string(),
        space_id: actor.space_id.to_string(),
    })
}

async fn transcript_h(
    State(state): State<PhoneCallPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let run = async {
        let Some(service) = &state.service else {
            return Err(not_found(UNAVAILABLE));
        };
        let actor = actor_of(&actor)?;
        let input = input_of(&body)?;
        let call_id = call_id_of(&input)?;
        let (status, lines) = service.transcript(&actor, &call_id).await.map_err(service_error)?;
        Ok(json!({
            "callId": call_id,
            "status": status,
            "lines": lines,
        }))
    };
    match run.await {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(error) => error_response(error),
    }
}

async fn end_h(
    State(state): State<PhoneCallPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let run = async {
        let Some(service) = &state.service else {
            return Err(not_found(UNAVAILABLE));
        };
        let actor = actor_of(&actor)?;
        let input = input_of(&body)?;
        let call_id = call_id_of(&input)?;
        service.end(&actor, &call_id).await.map_err(service_error)?;
        Ok(Value::Null)
    };
    match run.await {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(error) => error_response(error),
    }
}

async fn say_h(
    State(state): State<PhoneCallPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let run = async {
        let Some(service) = &state.service else {
            return Err(not_found(UNAVAILABLE));
        };
        let actor = actor_of(&actor)?;
        let input = input_of(&body)?;
        let call_id = call_id_of(&input)?;
        let text = input
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(RpcError::validation_failed)?;
        let text = text.trim();
        let units = text.encode_utf16().count();
        if text.is_empty() || units > 1000 {
            return Err(RpcError::validation_failed());
        }
        service.say(&actor, &call_id, text).await.map_err(service_error)?;
        Ok(Value::Null)
    };
    match run.await {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(error) => error_response(error),
    }
}
