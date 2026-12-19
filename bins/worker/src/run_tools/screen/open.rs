//! `open_path` and `launch_app` (TOOL-18 T18-9):
//! one provider action through `computer_act`'s
//! machinery, with the model's path made workspace
//! stored form first (TS `open_path`/`launch_app`
//! in `run-tools-computer.ts`). A URL scheme is a
//! URL; anything else — `file:`, `javascript:` —
//! is a workspace path.

use std::sync::Arc;

use rakazo_adapters::computers::{ComputerActionRequest, SandboxError, SandboxProvider};
use rakazo_core::computer_actions::ComputerAction;
use serde_json::json;

use super::super::context::RunToolContext;
use super::super::files::{arg_string, record_action, stored_scope};
use super::super::reply::{ToolCall, ToolError, ToolReply};
use super::act::settle_ms_arg;
use super::lease::screen_blocked;
use super::observe::format_observation;
use super::provider_action;

/// One singleton action through the provider,
/// formatted as the observation reply (TS
/// `actOnComputer` over `computerScreenToolResult`).
pub(super) async fn act_singleton(
    ctx: &RunToolContext,
    call: &ToolCall,
    record_kind: &str,
    target: &str,
    action: ComputerAction,
    note: String,
) -> Result<ToolReply, ToolError> {
    let Some(computer) = &ctx.computer else {
        return Err(ToolError::Failed(
            super::super::files::NO_COMPUTER.to_owned(),
        ));
    };
    if let Some(blocked) = screen_blocked(ctx, false).await {
        return Ok(ToolReply::new(json!({ "error": blocked })));
    }
    computer.mark_dirty();
    let outcome: Result<ToolReply, ToolError> = async {
        let ready = computer.get("tool", &call.name).await?;
        let adapter = computer.adapter_ctx(&ready);
        let result = computer
            .sandbox()
            .act(
                &ready.reference,
                ComputerActionRequest {
                    actions: vec![provider_action(&action)],
                    observe: Some(true),
                    settle_ms: Some(settle_ms_arg(call.args.get("settle_ms"))),
                },
                &adapter,
            )
            .await;
        match result {
            Ok(result) => match result.observation {
                Some(observation) => Ok(format_observation(ctx, &observation, &note, None).await),
                None => Ok(ToolReply::new(
                    json!({ "ok": true, "completed": result.completed }),
                )),
            },
            Err(error @ SandboxError::ScreenUnavailable) => {
                Ok(ToolReply::new(json!({ "error": error.to_string() })))
            }
            Err(error) => Err(ToolError::Failed(error.to_string())),
        }
    }
    .await;
    match &outcome {
        Ok(_) => {
            record_action(ctx, call, record_kind, target, None, None).await;
        }
        Err(error) => {
            let text = error.to_string();
            record_action(ctx, call, record_kind, target, Some(&text), None).await;
        }
    }
    outcome
}

fn is_web_url(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// `open_path`: a URL opens as itself; every other
/// value resolves as a workspace path (TS checks
/// `^https?://` case-insensitively, and `file:` /
/// `javascript:` therefore stay paths).
pub async fn open_path(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    let requested = arg_string(&call.args, "path", "");
    let stored = if is_web_url(&requested) {
        requested.clone()
    } else {
        let scope = stored_scope(&ctx).await;
        match scope.resolve(&requested) {
            Ok(stored) => stored,
            Err(error) => {
                let text = error.to_string();
                record_action(&ctx, &call, "open_path", &requested, Some(&text), None).await;
                return Err(ToolError::Failed(text));
            }
        }
    };
    act_singleton(
        &ctx,
        &call,
        "open_path",
        &requested,
        ComputerAction::Open { path: stored },
        format!("opened {requested}"),
    )
    .await
}

/// `launch_app`: one focus action, application
/// trimmed, URI only when the model sent one.
pub async fn launch_app(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    let application = arg_string(&call.args, "application", "").trim().to_owned();
    let uri = match call.args.get("uri") {
        None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => None,
        Some(serde_json::Value::String(text)) if text.is_empty() => None,
        Some(other) => Some(rakazo_core::computer_actions::js_string(other)),
    };
    act_singleton(
        &ctx,
        &call,
        "launch_app",
        &application,
        ComputerAction::Focus {
            application: application.clone(),
            uri,
        },
        format!("launched {application}"),
    )
    .await
}
