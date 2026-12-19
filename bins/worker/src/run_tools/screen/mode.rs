//! `enter_computer_mode` / `leave_computer_mode`
//! (TOOL-18 T18-1): exactly one is offered, by the
//! turn's mode. TS runs the switch in the pi
//! runtime (tool partition and model swap); the
//! Rust runtime has no mode partition yet, so the
//! handlers return the transition's own result —
//! the goal or summary echoed as text, empty
//! details — and the partition swap stays a seam.

use std::sync::Arc;

use super::super::context::RunToolContext;
use super::super::registry::{Offer, ToolSpec};
use super::super::reply::{ToolCall, ToolError, ToolReply};

fn entered(ctx: &RunToolContext) -> bool {
    ctx.graphical_tools_allowed && !ctx.in_computer_mode && ctx.computer.is_some()
}

fn left(ctx: &RunToolContext) -> bool {
    ctx.graphical_tools_allowed && ctx.in_computer_mode && ctx.computer.is_some()
}

async fn transition(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
    field: &str,
) -> Result<ToolReply, ToolError> {
    let text = super::super::files::arg_string(&call.args, field, "");
    let _ = &ctx;
    let mut reply = ToolReply::new(serde_json::Value::String(text));
    reply.stored = Some(serde_json::json!({}));
    Ok(reply)
}

pub async fn enter_computer_mode(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    transition(ctx, call, "goal").await
}

pub async fn leave_computer_mode(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    transition(ctx, call, "summary").await
}

/// Register the two mode transitions (T18-1).
pub fn register_modes(registrar: &mut super::super::registry::ToolRegistrar) {
    registrar.tool({
        let mut spec = ToolSpec::read_only(
            "enter_computer_mode",
            "Hand off a concrete GUI goal to computer mode before any browser or desktop action. Call this alone; computer mode continues in the same run.",
            Arc::new(|ctx, call| Box::pin(enter_computer_mode(ctx, call))),
        );
        spec.input_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "goal": { "type": "string", "minLength": 1 },
            },
            "required": ["goal"],
            "additionalProperties": false,
        });
        spec.order = super::super::registry::ToolOrder::Sequential;
        spec.offer = Arc::new(|ctx: &RunToolContext| {
            if entered(ctx) && !ctx.disabled_tools.contains("enter_computer_mode") {
                Offer::Offered
            } else {
                Offer::Hidden
            }
        });
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::read_only(
            "leave_computer_mode",
            "Finish computer work and return a summary to the main model in this same run. Call this alone.",
            Arc::new(|ctx, call| Box::pin(leave_computer_mode(ctx, call))),
        );
        spec.input_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "summary": { "type": "string", "minLength": 1 },
            },
            "required": ["summary"],
            "additionalProperties": false,
        });
        spec.order = super::super::registry::ToolOrder::Sequential;
        spec.offer = Arc::new(|ctx: &RunToolContext| {
            if left(ctx) && !ctx.disabled_tools.contains("leave_computer_mode") {
                Offer::Offered
            } else {
                Offer::Hidden
            }
        });
        spec
    });
}
