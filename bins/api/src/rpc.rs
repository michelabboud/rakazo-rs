//! TS sources: ~/projects/rakazo/apps/api/src/http/rpc-route.ts (mount),
//! ~/projects/rakazo/apps/api/src/rpc-errors.ts (`handleRpcError`) and
//! ~/projects/rakazo/apps/api/src/client-error-status.ts
//! (`clientErrorStatus` table ported verbatim below).
//!
//! Wire shape (oRPC standard serializer): requests are a JSON envelope
//! `{"json": <input>}`; success answers `{"json": <output>}`; errors answer
//! `{"json": {code, message, status}}` at the mapped HTTP status (plus
//! `data` when the error carries a payload — TS `router.test.ts` error
//! assertions, mobile `api.ts` `parsed.json` error read). The merged
//! router additionally normalizes every other module's bare error body
//! into this envelope in `app.rs` (`wrap_rpc_error_envelope`).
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

/// The oRPC code string for a kind (TS `ClientErrorKind` names).
pub fn kind_code(kind: ClientErrorKind) -> &'static str {
    match kind {
        ClientErrorKind::BadRequest => "BAD_REQUEST",
        ClientErrorKind::Unauthorized => "UNAUTHORIZED",
        ClientErrorKind::Forbidden => "FORBIDDEN",
        ClientErrorKind::NotFound => "NOT_FOUND",
        ClientErrorKind::Conflict => "CONFLICT",
        ClientErrorKind::UnprocessableContent => "UNPROCESSABLE_CONTENT",
        ClientErrorKind::TooManyRequests => "TOO_MANY_REQUESTS",
        ClientErrorKind::ServiceUnavailable => "SERVICE_UNAVAILABLE",
    }
}

/// HTTP status for a standard oRPC code string, if it is one of the
/// `client-error-status.ts` kinds. Custom codes (`SPACE_PAUSED`,
/// `CHAT_MOVED`, …) are not in the table and return `None`.
pub fn code_status(code: &str) -> Option<u16> {
    Some(client_error_status(match code {
        "BAD_REQUEST" => ClientErrorKind::BadRequest,
        "UNAUTHORIZED" => ClientErrorKind::Unauthorized,
        "FORBIDDEN" => ClientErrorKind::Forbidden,
        "NOT_FOUND" => ClientErrorKind::NotFound,
        "CONFLICT" => ClientErrorKind::Conflict,
        "UNPROCESSABLE_CONTENT" => ClientErrorKind::UnprocessableContent,
        "TOO_MANY_REQUESTS" => ClientErrorKind::TooManyRequests,
        "SERVICE_UNAVAILABLE" => ClientErrorKind::ServiceUnavailable,
        _ => return None,
    }))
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

/// Client-visible message for input-validation failures. TS oRPC answers
/// validation with this generic text and keeps the issues server-side
/// (`rpc-errors.ts` validation logging; core `user-error` treats the
/// string as technical copy) — serde detail must not leak into it.
pub const VALIDATION_FAILED_MESSAGE: &str = "Input validation failed";

impl RpcError {
    fn of(kind: ClientErrorKind, message: impl Into<String>) -> Self {
        Self {
            code: kind_code(kind),
            message: message.into(),
            status: client_error_status(kind),
        }
    }

    pub fn not_found(procedure: &str) -> Self {
        Self::of(
            ClientErrorKind::NotFound,
            format!("Procedure {procedure} not found"),
        )
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::of(ClientErrorKind::BadRequest, message)
    }

    /// Generic validation failure (see [`VALIDATION_FAILED_MESSAGE`]);
    /// callers log the serde detail server-side instead of embedding it.
    pub fn validation_failed() -> Self {
        Self::of(ClientErrorKind::BadRequest, VALIDATION_FAILED_MESSAGE)
    }

    pub fn unauthorized() -> Self {
        Self::of(ClientErrorKind::Unauthorized, "Unauthorized")
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::of(ClientErrorKind::Forbidden, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::of(ClientErrorKind::Conflict, message)
    }

    pub fn unprocessable(message: impl Into<String>) -> Self {
        Self::of(ClientErrorKind::UnprocessableContent, message)
    }

    pub fn too_many_requests(message: impl Into<String>) -> Self {
        Self::of(ClientErrorKind::TooManyRequests, message)
    }

    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self::of(ClientErrorKind::ServiceUnavailable, message)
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
                // Serde detail stays server-side (TS keeps validation
                // issues in the log, never in the client message).
                tracing::warn!(error = %err, "rpc request body is not valid JSON");
                return error_response(RpcError::validation_failed());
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

/// The TS oRPC error body object (before the `json` envelope): exactly
/// `{code, message, status}`, plus `data` when a payload is carried
/// (mobile reads `error.data`, `api.ts` httpError call site).
pub fn error_body(err: &RpcError, data: Option<Value>) -> Value {
    let mut body = json!({
        "code": err.code,
        "message": err.message,
        "status": err.status,
    });
    if let Some(data) = data {
        body["data"] = data;
    }
    body
}

/// Answers an RPC error in the TS wire shape: HTTP status from the error,
/// body `{"json": {code, message, status}}`.
pub fn error_response(err: RpcError) -> Response {
    error_response_with_data(err, None)
}

/// [`error_response`] with an optional `data` payload on the error object
/// (wave7 F4: TS `ORPCError` may carry `data`; mobile surfaces it).
pub fn error_response_with_data(err: RpcError, data: Option<Value>) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = error_body(&err, data);
    (status, Json(json!({ "json": body }))).into_response()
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
    let parsed: RunsListInput = serde_json::from_value(input.clone()).map_err(|err| {
        tracing::warn!(error = %err, "runs.list input is invalid");
        RpcError::validation_failed()
    })?;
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
        // Generic client message; serde detail stays in the log (F5).
        assert_eq!(err.message, VALIDATION_FAILED_MESSAGE);
    }

    #[test]
    fn error_body_wraps_in_json_envelope() {
        let err = RpcError::validation_failed();
        assert_eq!(
            error_body(&err, None),
            json!({"code": "BAD_REQUEST", "message": "Input validation failed", "status": 400})
        );
        let with_data = error_body(&err, Some(json!({"reason": "stale"})));
        assert_eq!(with_data["data"], json!({"reason": "stale"}));
        let mut keys: Vec<&str> = with_data
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["code", "data", "message", "status"]);
    }

    #[test]
    fn kind_constructors_match_status_table() {
        for (err, code, status) in [
            (RpcError::unauthorized(), "UNAUTHORIZED", 401),
            (RpcError::forbidden("no"), "FORBIDDEN", 403),
            (RpcError::conflict("dup"), "CONFLICT", 409),
            (RpcError::unprocessable("bad"), "UNPROCESSABLE_CONTENT", 422),
            (
                RpcError::too_many_requests("slow"),
                "TOO_MANY_REQUESTS",
                429,
            ),
            (
                RpcError::service_unavailable("down"),
                "SERVICE_UNAVAILABLE",
                503,
            ),
        ] {
            assert_eq!(err.code, code);
            assert_eq!(err.status, status);
            assert_eq!(code_status(code), Some(status));
        }
        assert_eq!(code_status("SPACE_PAUSED"), None);
    }
}
