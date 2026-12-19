//! `computer_act` (TOOL-18 T18-5/T18-6/T18-7):
//! parse the batch, refuse a stuck visual repeat,
//! count any approved payment just before the
//! press, act, and look at the result. TS:
//! `computer_act` in `run-tools-computer.ts`.

use std::sync::Arc;

use rakazo_adapters::computers::{ComputerActionRequest, SandboxError, SandboxProvider};
use serde_json::json;

use rakazo_core::computer_actions::{
    computer_visual_action_key, parse_computer_actions, unchanged_visual_action_blocked,
    unchanged_visual_loop_text,
};

use super::super::context::RunToolContext;
use super::super::reply::{ToolCall, ToolError, ToolReply};
use super::lease::screen_blocked;
use super::observe::format_observation;
use super::provider_action;

/// `settleMsArg` (TS `tool-text.ts`): a finite
/// number stands, anything else waits 350 ms.
pub(super) fn settle_ms_arg(value: Option<&serde_json::Value>) -> u64 {
    let number = match value {
        Some(serde_json::Value::Number(number)) => number.as_f64(),
        Some(serde_json::Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    match number {
        Some(number) if number.is_finite() => number.max(0.0) as u64,
        _ => 350,
    }
}

pub async fn computer_act(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    let Some(computer) = &ctx.computer else {
        return Err(ToolError::Failed(
            super::super::files::NO_COMPUTER.to_owned(),
        ));
    };
    if let Some(blocked) = screen_blocked(&ctx, false).await {
        return Ok(ToolReply::new(json!({ "error": blocked })));
    }
    let actions =
        parse_computer_actions(call.args.get("actions").unwrap_or(&serde_json::Value::Null))
            .map_err(ToolError::Failed)?;
    let visual_key = computer_visual_action_key(&actions);
    {
        let state = ctx.screen.lock().expect("screen lock");
        if unchanged_visual_action_blocked(&state.streak, &actions) {
            let (text, details) = unchanged_visual_loop_text(&state.streak);
            let mut reply = ToolReply::new(serde_json::Value::String(text));
            reply.stored = Some(details);
            return Ok(reply);
        }
    }
    computer.mark_dirty();
    let outcome: Result<ToolReply, ToolError> = async {
        let ready = computer.get("tool", &call.name).await?;
        // Counted just before the press; a desktop
        // press is never known not to have happened.
        if let Some(refused) = ctx.deps.payment_gate.count_payment(&ctx, &call).await {
            return Ok(ToolReply::new(json!({ "error": refused })));
        }
        let adapter = computer.adapter_ctx(&ready);
        let observe = call.args.get("observe") != Some(&serde_json::Value::Bool(false));
        let result = computer
            .sandbox()
            .act(
                &ready.reference,
                ComputerActionRequest {
                    actions: actions.iter().map(provider_action).collect(),
                    observe: Some(observe),
                    settle_ms: Some(settle_ms_arg(call.args.get("settle_ms"))),
                },
                &adapter,
            )
            .await;
        match result {
            Ok(result) => match result.observation {
                Some(observation) => {
                    let note = format!(
                        "completed {} computer action{}",
                        result.completed,
                        if result.completed == 1 { "" } else { "s" }
                    );
                    Ok(format_observation(&ctx, &observation, &note, visual_key.as_deref()).await)
                }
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
    outcome
}
