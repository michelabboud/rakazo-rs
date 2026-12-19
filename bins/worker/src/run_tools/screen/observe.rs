//! `computer_observe` and the observation reply
//! every screen tool formats through (TOOL-18
//! T18-4): TS `captureBotScreen` and
//! `formatObservation` in `run-tools-computer.ts`
//! over `observationToolResult` in
//! `computer-tools.ts`.

use std::sync::Arc;

use rakazo_adapters::computers::{ComputerObservation, SandboxError, SandboxProvider};
use serde_json::json;

use super::super::context::RunToolContext;
use super::super::reply::{ToolCall, ToolError, ToolImage, ToolReply};
use super::lease::screen_blocked;

/// What one observation formats to (TS
/// `formatObservation`): the guard advances on the
/// frame, a fresh frame's picture rides along and
/// is kept as a step screenshot, an unchanged frame
/// omits it and says the previous one still holds.
pub(super) async fn format_observation(
    ctx: &RunToolContext,
    observation: &ComputerObservation,
    note: &str,
    visual_action_key: Option<&str>,
) -> ToolReply {
    let (previous_frame_id, unchanged_count) = {
        let mut state = ctx.screen.lock().expect("screen lock");
        let (next, _) = rakazo_core::computer_actions::advance_unchanged_visual_guard(
            &state.streak,
            &observation.frame_id,
            visual_action_key,
        );
        state.streak = next;
        state.must_look = false;
        let previous = state.last_frame_id.clone();
        state.last_frame_id = Some(observation.frame_id.clone());
        (
            previous,
            if visual_action_key.is_some() {
                state.streak.count
            } else {
                0
            },
        )
    };
    // A browser window's title is the page title,
    // which can echo a signed-in username.
    let active_window = observation.active_window.as_ref().map(|window| {
        let mut value = serde_json::to_value(window).unwrap_or(serde_json::Value::Null);
        if let Some(title) = window.title.clone()
            && let Some(object) = value.as_object_mut()
        {
            object.insert("title".to_owned(), json!(ctx.redact(&title)));
        }
        value
    });
    let cursor = serde_json::to_value(&observation.cursor).unwrap_or(serde_json::Value::Null);
    let cursor = if observation.cursor.is_some() {
        Some(cursor)
    } else {
        None
    };
    let (text, details, unchanged) = rakazo_core::computer_actions::observation_tool_text(
        &rakazo_core::computer_actions::ObservationText {
            note,
            frame_id: &observation.frame_id,
            captured_at: &observation.captured_at,
            width: observation.width,
            height: observation.height,
            cursor: cursor.as_ref(),
            active_window: active_window.as_ref(),
            previous_frame_id: previous_frame_id.as_deref(),
            unchanged_visual_count: unchanged_count,
        },
    );
    let mut reply = ToolReply {
        value: serde_json::Value::String(text),
        images: Vec::new(),
        stored: Some(details),
        store_effect: true,
        finish: super::super::reply::Finish::Continue,
    };
    if !unchanged {
        // Kept as the reply's last picture (TS
        // `saveLatestStepScreenshot`): a failed save
        // leaves the image for this call only.
        let deps = rakazo_db::run_artifacts::FileDeps {
            pool: ctx.deps.pool.clone(),
            files: ctx.deps.files.clone(),
            ring: ctx.deps.ring.clone(),
            max_upload_size_bytes: None,
        };
        if let Err(error) = rakazo_db::run_artifacts::store_step_screenshot(
            &deps,
            &rakazo_db::run_artifacts::ScreenshotOwner {
                space_id: &ctx.run.space_id,
                user_id: &ctx.run.user_id,
                bot_id: &ctx.run.bot_id,
                group_id: ctx.run.group_id.as_deref(),
                run_id: &ctx.run.run_id,
            },
            observation.mime_type.as_str(),
            &observation.image,
        )
        .await
        {
            tracing::warn!(%error, "step screenshot could not be kept");
        }
        reply.images.push(ToolImage {
            mime_type: observation.mime_type.as_str().to_owned(),
            data: observation.image.clone(),
        });
    }
    reply
}

/// Capture only the screen assigned to this run,
/// subject to its screen turn (TS `captureBotScreen`):
/// `Ok` the observation, or `Err` the text the tool
/// returns as its error.
pub(super) async fn capture_bot_screen(
    ctx: &RunToolContext,
    tool_name: &str,
) -> Result<Result<ComputerObservation, ToolReply>, ToolError> {
    if let Some(blocked) = screen_blocked(ctx, true).await {
        return Ok(Err(ToolReply::new(json!({ "error": blocked }))));
    }
    let Some(computer) = &ctx.computer else {
        return Err(ToolError::Failed(
            super::super::files::NO_COMPUTER.to_owned(),
        ));
    };
    let ready = computer.get("tool", tool_name).await?;
    if ctx.signal.is_aborted() {
        return Err(ToolError::Failed("aborted".to_owned()));
    }
    let adapter = computer.adapter_ctx(&ready);
    match computer.sandbox().observe(&ready.reference, &adapter).await {
        Ok(observation) => Ok(Ok(observation)),
        Err(error @ SandboxError::ScreenUnavailable) => {
            Ok(Err(ToolReply::new(json!({ "error": error.to_string() }))))
        }
        Err(error) => Err(ToolError::Failed(error.to_string())),
    }
}

/// `computer_observe` (T18-4): picture, cursor,
/// window and size, with the unchanged guard.
pub async fn computer_observe(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    match capture_bot_screen(&ctx, &call.name).await? {
        Ok(observation) => {
            Ok(format_observation(&ctx, &observation, "computer observed", None).await)
        }
        Err(reply) => Ok(reply),
    }
}
