//! `request_takeover` and its pause completion
//! (TOOL-18 T18-11): the tool ends the turn, the
//! run waits, and the lease is held a day against
//! the ordinary expiry. TS: the pi conversion in
//! `pi-runtime-tools.ts` and `pauseForTakeover` in
//! `run-turn-pause.ts`.

use std::sync::Arc;

use super::super::context::RunToolContext;
use super::super::execute::RunToolExecutor;
use super::super::reply::{Finish, ToolCall, ToolError, ToolReply};

/// The computer card's pending state (TS
/// `TAKEOVER_COMPUTER_PENDING_STATE`).
pub const TAKEOVER_PENDING_STATE: &str = "Needs you";

/// The tool itself: a terminating pause result the
/// loop turns into the takeover event (TS returns
/// the same `{ ok: true }` after the conversion).
pub async fn request_takeover(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    let _ = &ctx;
    let reason = super::super::files::arg_string(&call.args, "reason", "I need you on the screen.");
    let mut reply = ToolReply::new(rakazo_adapters::tools_executor::takeover_paused_result(
        &call.execution_id,
        &reason,
    ));
    reply.finish = Finish::Pause;
    Ok(reply)
}

/// Complete the pause the takeover event carries
/// (TS `pauseForTakeover`, adapted to the dispatch
/// arm): bring the computer up, schedule its sleep,
/// hold the lease, post the card, and wait. Returns
/// whether the run waited (a lost lease does not).
pub async fn pause_for_takeover_event(
    executor: &RunToolExecutor,
    store: &crate::run_store::RunStore,
    run_id: &str,
    fence: i64,
    reason: &str,
) -> Result<bool, String> {
    let ctx = executor.context();
    let computer = executor
        .computer()
        .ok_or_else(|| "no computer is configured for this bot".to_owned())?;
    let ready = computer
        .get("tool", "request_takeover")
        .await
        .map_err(|error| error.to_string())?;
    if let Some(lifecycle) = &ctx.deps.computer_lifecycle {
        rakazo_computers::control::schedule_computer_sleep(&lifecycle.jobs, &ready.row.id).await;
    }
    let held = computer
        .pause_for_takeover()
        .await
        .map_err(|error| error.to_string())?;
    if !held {
        return Err("Computer lease expired before takeover".to_owned());
    }
    computer.set_held_for_takeover(true);
    ctx.post_blocks(vec![serde_json::json!({
        "kind": "computer",
        "state": TAKEOVER_PENDING_STATE,
        "text": ctx.redact(reason),
    })])
    .await
    .map_err(|error| error.to_string())?;
    store
        .transition_fenced(
            run_id,
            rakazo_contracts::ids::RunStatus::WaitingTakeover,
            fence,
        )
        .await
        .map_err(|error| error.to_string())
}
