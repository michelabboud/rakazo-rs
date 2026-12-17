//! The person's own computer tools (ACC-24): `shell`,
//! `observe`, and `act` against a paired desktop,
//! plus `list`. Offering reads the turn-start facts
//! (F1/F2); every call rechecks the connection
//! (M1–M3) and the owner rules (D3). TS source:
//! `run-tools-user-computer.ts`.

pub mod decide;
pub mod screen;
pub mod shell;

use std::sync::Arc;

use rakazo_adapters::paired_computer::ConnectedDevice;
use rakazo_core::computers::host_screen::{
    USER_COMPUTER_LIST_TOOL, USER_COMPUTER_SCREEN_TOOLS, USER_COMPUTER_SHELL_TOOL,
    has_screen_control,
};
use serde_json::Value;

use super::context::{RunToolContext, ToolDeps};
use super::facts::UserComputerState;
use super::registry::{Offer, ToolRegistrar, ToolSpec};
use super::reply::{ToolCall, ToolError, ToolReply};

/// No paired computer is connected (or none was
/// offered to this run).
pub const USER_COMPUTER_UNAVAILABLE: &str = "The user's computer is not connected. If the task needs it, ask them to open the Rakazo desktop app and turn on \"Let bots use this computer\" in its settings.";
/// Lookup failed: not the same claim as disconnected.
pub const LOOKUP_FAILED: &str =
    "Could not reach the user's computer just now. Try again shortly.";
/// The named computer is not connected for this user.
pub const TARGET_UNAVAILABLE: &str = "The selected computer is disconnected or not allowed for this user. Use user_computer_list to see available computers.";
/// The connected computer cannot run commands.
pub const SCREEN_ONLY: &str = "That computer allows screen control only. Use the screen tools, or pass another computerId from user_computer_list.";
/// The connected computer cannot control its screen.
pub const NO_SCREEN_CONTROL: &str = "That computer has no screen control. Use user_computer_list and pass the computerId of a Mac or Windows computer.";

/// The `computerId` argument, when given well-formed
/// (TS `requestedComputer`).
pub fn requested_computer(args: &Value) -> Result<Option<String>, String> {
    match args.get("computerId") {
        None => Ok(None),
        Some(Value::String(text))
            if !text.trim().is_empty() && text.chars().count() <= 64 =>
        {
            Ok(Some(text.clone()))
        }
        Some(_) => Err(
            "computerId must be a non-empty computer id from user_computer_list.".to_owned(),
        ),
    }
}

/// Why a connected device cannot run this tool
/// (TS `userComputerMismatch`).
pub fn mismatch_for(tool_name: &str, platform: Option<&str>, screen_only: bool) -> Option<&'static str> {
    if USER_COMPUTER_SCREEN_TOOLS.contains(&tool_name) {
        if has_screen_control(platform) {
            None
        } else {
            Some(NO_SCREEN_CONTROL)
        }
    } else if screen_only {
        Some(SCREEN_ONLY)
    } else {
        None
    }
}

pub enum ConnectedError {
    /// No owner, no gateway, or nothing connected:
    /// the caller picks between the unavailable and
    /// target-unavailable texts by whether an id was named.
    NotConnected,
    /// The lookup itself failed.
    LookupFailed,
}

/// The connected paired computer for one call,
/// rechecked now (M2/M3); a failed lookup reads
/// differently from a disconnected computer (M3).
pub async fn connected_user_computer(
    ctx: &RunToolContext,
    computer_id: Option<&str>,
) -> Result<ConnectedDevice, ConnectedError> {
    let (Some(owner), Some(gateway)) = (ctx.user_computer_owner.as_deref(), ctx.deps.computers.as_ref()) else {
        return Err(ConnectedError::NotConnected);
    };
    match gateway.connected(owner, computer_id).await {
        Ok(Some(device)) => Ok(device),
        Ok(None) => Err(ConnectedError::NotConnected),
        Err(error) => {
            tracing::warn!(error = %error, "user_computer.lookup_failed");
            Err(ConnectedError::LookupFailed)
        }
    }
}

/// The model-visible text for a connection failure.
pub fn connected_error_text(error: &ConnectedError, has_target: bool) -> String {
    match error {
        ConnectedError::LookupFailed => LOOKUP_FAILED.to_owned(),
        ConnectedError::NotConnected => {
            if has_target {
                TARGET_UNAVAILABLE.to_owned()
            } else {
                USER_COMPUTER_UNAVAILABLE.to_owned()
            }
        }
    }
}

/// The handler's opening checks (M1): well-formed
/// target, connected now, able to run this tool.
pub async fn target_device(
    ctx: &RunToolContext,
    tool_name: &str,
    args: &Value,
) -> Result<ConnectedDevice, String> {
    let computer_id = requested_computer(args)?;
    let device = connected_user_computer(ctx, computer_id.as_deref())
        .await
        .map_err(|error| connected_error_text(&error, computer_id.is_some()))?;
    if let Some(text) = mismatch_for(tool_name, Some(&device.platform), device.screen_only) {
        return Err(text.to_owned());
    }
    Ok(device)
}

/// G4's pre-card mismatch: a connected computer that
/// cannot do what the tool needs refuses before any
/// card or effect row. `None` proceeds (offline or
/// unchecked is left to the call).
pub async fn mismatch(ctx: &RunToolContext, tool_name: &str, args: &Value) -> Option<String> {
    let computer_id = requested_computer(args).ok().flatten();
    let device = connected_user_computer(ctx, computer_id.as_deref())
        .await
        .ok()?;
    mismatch_for(tool_name, Some(&device.platform), device.screen_only).map(str::to_owned)
}

/// Shared `prepare` for the three gated tools (D3):
/// the owner-device recheck. The B1 mismatch refusal
/// lives in the gate plan (G4), before any card.
pub async fn prepare_owner_device(
    ctx: &RunToolContext,
    _prepared: &mut super::reply::PreparedCall,
) -> Result<(), ToolError> {
    if let Some(message) =
        super::owner_device::owner_device_refusal_for(ctx, super::owner_device::DeviceKind::Computer)
            .await?
    {
        return Err(ToolError::Failed(message));
    }
    Ok(())
}

/// F1: shell is offered when any paired computer can
/// run commands (paired, not connected, at turn start).
pub fn offer_shell(ctx: &RunToolContext) -> Offer {
    if ctx.user_computer_owner.is_some()
        && ctx.user_computer_shell
        && !ctx.disabled_tools.contains(USER_COMPUTER_SHELL_TOOL)
    {
        Offer::Offered
    } else {
        Offer::Hidden
    }
}

/// F2: the screen tools are offered the same way,
/// when any paired computer can control its screen.
pub fn offer_screen(ctx: &RunToolContext) -> Offer {
    if ctx.user_computer_owner.is_some()
        && ctx.user_computer_screen
        && !ctx.disabled_tools.contains(USER_COMPUTER_SHELL_TOOL)
    {
        Offer::Offered
    } else {
        Offer::Hidden
    }
}

/// Register the own-computer tools.
pub fn register(registrar: &mut ToolRegistrar, deps: &ToolDeps) {
    shell::register(registrar, deps);
    screen::register(registrar, deps);
    registrar.tool({
        let mut spec = ToolSpec::effect(
            USER_COMPUTER_LIST_TOOL,
            "List the user's connected, allowed computers with computerId, name, platform and bound (the computer used when computerId is omitted). Pass computerId to user_computer_shell, user_computer_observe or user_computer_act to target one explicitly.",
            Arc::new(|ctx, call| Box::pin(list(ctx, call))),
        );
        spec.input_schema = serde_json::json!({ "type": "object", "properties": {} });
        spec.offer = Arc::new(|ctx| {
            if ctx.user_computer_owner.is_some()
                && ctx.user_computer != UserComputerState::None
                && !ctx.disabled_tools.contains(USER_COMPUTER_LIST_TOOL)
            {
                Offer::Offered
            } else {
                Offer::Hidden
            }
        });
        spec
    });
}

async fn list(ctx: Arc<RunToolContext>, _call: ToolCall) -> Result<ToolReply, ToolError> {
    let (Some(owner), Some(gateway)) = (ctx.user_computer_owner.clone(), ctx.deps.computers.clone()) else {
        return Err(ToolError::Failed(USER_COMPUTER_UNAVAILABLE.to_owned()));
    };
    let devices = gateway.list(&owner).await.map_err(|error| {
        tracing::warn!(error = %error, "paired computers list failed");
        ToolError::Storage
    })?;
    let listed: Vec<Value> = devices
        .iter()
        .filter(|device| device.connected)
        .map(|device| {
            serde_json::json!({
                "computerId": device.device_id,
                "name": device.name,
                "platform": device.platform,
                "bound": device.bound.unwrap_or(false),
            })
        })
        .collect();
    Ok(ToolReply::new(serde_json::json!({ "computers": listed })))
}
