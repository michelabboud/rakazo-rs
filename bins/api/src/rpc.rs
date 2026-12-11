//! TS sources: ~/projects/rakazo/apps/api/src/http/rpc-route.ts (mount),
//! ~/projects/rakazo/apps/api/src/rpc-errors.ts (`handleRpcError`) and
//! ~/projects/rakazo/apps/api/src/client-error-status.ts
//! (`clientErrorStatus` table ported verbatim below).
//!
//! Wire shape (oRPC standard serializer): requests are a JSON envelope
//! `{"json": <input>}`; success answers `{"json": <output>}`; errors answer
//! a typed envelope `{code, message, status}` at the mapped HTTP status.
//! Unknown procedures are `NOT_FOUND` (404), as oRPC answers an unmatched
//! procedure path.
//!
//! Implemented procedures (in-memory fixtures over `rakazo-contracts` types):
//! `runs.list`, `bots.list`. Everything else returns the typed 404.
//! TODO(wave-5+): session/actor resolution (`requestSession`), the remaining
//! 15 RPC domains against `rakazo-db`, and TS's body-limit signed-out rule.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rakazo_contracts::{
    bots::Bot,
    bots_rpc::BotsListOutput,
    ids::{ComputerMode, ConversationMode, ReplyMode, RunStatus},
    runs::{RunActivityRow, RunTrigger, RunsListFilter, RunsListInput, RunsListOutput},
};
use serde_json::{Value, json};

use crate::app::AppState;

/// TS `client-error-status.ts` STATUS table, keyed by `ClientErrorKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientErrorKind {
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    UnprocessableContent,
    TooManyRequests,
    ServiceUnavailable,
}

/// TS `clientErrorStatus(kind)`.
pub fn client_error_status(kind: ClientErrorKind) -> u16 {
    match kind {
        ClientErrorKind::BadRequest => 400,
        ClientErrorKind::Unauthorized => 401,
        ClientErrorKind::Forbidden => 403,
        ClientErrorKind::NotFound => 404,
        ClientErrorKind::Conflict => 409,
        ClientErrorKind::UnprocessableContent => 422,
        ClientErrorKind::TooManyRequests => 429,
        ClientErrorKind::ServiceUnavailable => 503,
    }
}

/// Typed RPC error: oRPC code + mapped HTTP status (TS `ORPCError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub code: &'static str,
    pub message: String,
    pub status: u16,
}

impl RpcError {
    pub fn not_found(procedure: &str) -> Self {
        Self {
            code: "NOT_FOUND",
            message: format!("Procedure {procedure} not found"),
            status: client_error_status(ClientErrorKind::NotFound),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            code: "BAD_REQUEST",
            message: message.into(),
            status: client_error_status(ClientErrorKind::BadRequest),
        }
    }
}

/// POST /rpc/<domain>/<procedure> with a `{"json": ...}` envelope.
/// A bare (non-envelope) JSON body is also accepted as the input, and an
/// empty body is a null input, matching void-input procedures like bots.list.
pub async fn handle_rpc(
    State(_state): State<AppState>,
    Path((domain, procedure)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    let path = format!("{domain}/{procedure}");
    match dispatch(&domain, &procedure, &input) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => {
            tracing::warn!(rpc_procedure = %path, code = err.code, "rpc error");
            error_response(err)
        }
    }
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

/// The procedure registry. Only `runs.list` and `bots.list` are implemented
/// in this wave; every other procedure is a typed 404.
fn dispatch(domain: &str, procedure: &str, input: &Value) -> Result<Value, RpcError> {
    match (domain, procedure) {
        ("runs", "list") => runs_list(input),
        ("bots", "list") => bots_list(),
        _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
    }
}

fn runs_list(input: &Value) -> Result<Value, RpcError> {
    let parsed: RunsListInput = serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("runs.list input is invalid: {err}")))?;
    let runs: Vec<RunActivityRow> = fixture_runs()
        .into_iter()
        .filter(|run| match parsed.filter {
            // TS `listSpaceRuns` "active" view: runs not in a terminal state.
            RunsListFilter::Active => !matches!(
                run.status,
                RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
            ),
            RunsListFilter::Recent => true,
        })
        .filter(|run| parsed.status.is_none_or(|status| status == run.status))
        // TODO(wave-5+): honour `parsed.chats` once rows carry chat filters.
        .collect();
    Ok(serde_json::to_value(RunsListOutput { runs }).expect("RunsListOutput serializes"))
}

fn bots_list() -> Result<Value, RpcError> {
    Ok(serde_json::to_value(BotsListOutput::from(fixture_bots()))
        .expect("BotsListOutput serializes"))
}

fn fixture_runs() -> Vec<RunActivityRow> {
    vec![
        RunActivityRow {
            run_id: "run_fixture_active".into(),
            bot_id: "bot_fixture_chief".into(),
            bot_name: "Chief".into(),
            group_id: None,
            group_name: None,
            thread_id: "thread_fixture_chief".into(),
            status: RunStatus::Running,
            trigger: RunTrigger::User,
            browser_egress_route: None,
            notifications_enabled: true,
            prompt_snippet: "Summarize the plan".into(),
            agent_message: None,
            updated_at: "2026-12-11T00:00:00.000Z".into(),
        },
        RunActivityRow {
            run_id: "run_fixture_done".into(),
            bot_id: "bot_fixture_chief".into(),
            bot_name: "Chief".into(),
            group_id: None,
            group_name: None,
            thread_id: "thread_fixture_chief".into(),
            status: RunStatus::Completed,
            trigger: RunTrigger::Routine,
            browser_egress_route: None,
            notifications_enabled: true,
            prompt_snippet: "Nightly report".into(),
            agent_message: None,
            updated_at: "2026-12-10T00:00:00.000Z".into(),
        },
    ]
}

fn fixture_bot(id: &str, name: &str, thread_id: &str) -> Bot {
    Bot {
        meetings_enabled: None,
        id: id.into(),
        space_id: "space_fixture".into(),
        owner_id: None,
        name: name.into(),
        title: String::new(),
        description: String::new(),
        instructions: String::new(),
        instruction_history: None,
        color: "#2563eb".into(),
        avatar_set: None,
        avatar_set_pinned: None,
        default_avatar_set: None,
        notify_on_finish: true,
        pinned: false,
        section_id: None,
        archived_at: None,
        unread: false,
        snoozed_until: None,
        parent_bot_id: None,
        memory_scope: None,
        thread_id: thread_id.into(),
        preview: String::new(),
        status: "idle".into(),
        thread_status: None,
        run_error_id: None,
        computer_mode: ComputerMode::Team,
        updated_at: "2026-12-11T00:00:00.000Z".into(),
        created_at: "2026-12-11T00:00:00.000Z".into(),
        voice_id: None,
        auto_speak: false,
        model_provider: None,
        model_id: None,
        model_credential_id: None,
        thinking_level: None,
        team_chat_ambient_enabled: false,
        team_chat_rules: String::new(),
        cross_space_communication: None,
        daily_check_ins: None,
        fleet_management: true,
        reply_mode: ReplyMode::default(),
        conversation_mode: ConversationMode::default(),
        can_change_conversation_mode: None,
        disabled_builtin_tools: Vec::new(),
        webhook_configured: false,
        spawn_key: None,
        incoming_call: None,
    }
}

fn fixture_bots() -> Vec<Bot> {
    vec![
        fixture_bot("bot_fixture_chief", "Chief", "thread_fixture_chief"),
        fixture_bot("bot_fixture_helper", "Helper", "thread_fixture_helper"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_error_status_matches_ts_table() {
        assert_eq!(client_error_status(ClientErrorKind::BadRequest), 400);
        assert_eq!(client_error_status(ClientErrorKind::Unauthorized), 401);
        assert_eq!(client_error_status(ClientErrorKind::Forbidden), 403);
        assert_eq!(client_error_status(ClientErrorKind::NotFound), 404);
        assert_eq!(client_error_status(ClientErrorKind::Conflict), 409);
        assert_eq!(
            client_error_status(ClientErrorKind::UnprocessableContent),
            422
        );
        assert_eq!(client_error_status(ClientErrorKind::TooManyRequests), 429);
        assert_eq!(
            client_error_status(ClientErrorKind::ServiceUnavailable),
            503
        );
    }

    #[test]
    fn unknown_procedure_is_typed_not_found() {
        let err = dispatch("nope", "missing", &Value::Null).unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.status, 404);
    }

    #[test]
    fn runs_list_active_excludes_terminal_runs() {
        let out = runs_list(&json!({"filter": "active"})).unwrap();
        let runs = out["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["status"], "running");
        let recent = runs_list(&json!({"filter": "recent"})).unwrap();
        assert_eq!(recent["runs"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn runs_list_requires_filter() {
        let err = runs_list(&json!({})).unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.status, 400);
    }
}
