//! The bot's own-computer screen tools (TOOL-18):
//! `computer_observe`, `computer_act`, `open_path`,
//! `launch_app`, `enter_computer_mode`,
//! `leave_computer_mode` and `request_takeover` over
//! the run's computer (TOOL-43), gated by the screen
//! turn guard. TS: `run-tools-computer.ts` handlers
//! over `computer-tools.ts`, the lease and takeover
//! in `computer-lifecycle.ts` / `run-turn-pause.ts`.

pub mod act;
pub mod lease;
pub mod mode;
pub mod observe;
pub mod open;
pub mod takeover;

use std::sync::{Arc, Mutex};

use rakazo_adapters::computers::ComputerAction as ProviderAction;
use rakazo_core::computer_actions::{ComputerAction, UnchangedVisualStreak};

use super::context::{RunToolContext, ToolDeps};
use super::registry::{Offer, ToolSpec};

/// The payment check counted just before a press
/// (TOOL-18 T18-7, TS `countPayment`): `None` lets
/// the press go; `Some(text)` refuses it. BIL-18
/// implements the real check; until then the
/// deployment default finds nothing.
#[async_trait::async_trait]
pub trait PaymentCheck: Send + Sync {
    async fn count_payment(
        &self,
        ctx: &RunToolContext,
        call: &super::reply::ToolCall,
    ) -> Option<String>;

    /// Stop counting a purchase whose press clearly
    /// never happened (TOOL-19 J2): the page refused
    /// the step, or the code claim refused first.
    async fn release_payment(&self, _ctx: &RunToolContext, _call: &super::reply::ToolCall) {}
}

/// The default payment check: no purchase is counted.
pub struct NoPaymentCheck;

#[async_trait::async_trait]
impl PaymentCheck for NoPaymentCheck {
    async fn count_payment(
        &self,
        _ctx: &RunToolContext,
        _call: &super::reply::ToolCall,
    ) -> Option<String> {
        None
    }
}

/// Screen state one run carries between its screen
/// calls (TS `ctx.state.screen`): the control fence
/// last seen, whether a fresh look is owed, the last
/// frame the model saw, and the unchanged streak.
#[derive(Clone, Debug, Default)]
pub struct ScreenState {
    pub control_fence: Option<i64>,
    pub must_look: bool,
    pub last_frame_id: Option<String>,
    pub streak: UnchangedVisualStreak,
    /// Where the page browser last reported the
    /// page (TOOL-19 T19-10): the run's own record,
    /// never matched against hidden page text.
    pub page_url: Option<String>,
    /// A failed or unsure browser step may have
    /// moved the page (T19-10).
    pub page_url_uncertain: bool,
    /// Sites this run typed a wallet purchase's
    /// card or pay token into (BIL-18 A9): a later
    /// pay click there needs no second card, once.
    pub wallet_hosts: std::collections::HashSet<String>,
}

/// The screen state cell on the run context.
pub type ScreenCell = Mutex<ScreenState>;

/// Convert a core action to the provider's
/// (`computer_act` batches and the open/launch
/// singletons ride the same provider call).
pub fn provider_action(action: &ComputerAction) -> ProviderAction {
    match action {
        ComputerAction::Pointer {
            x,
            y,
            pointer_type,
            button,
        } => ProviderAction::Pointer {
            x: *x,
            y: *y,
            button: Some(button.clone()),
            pointer_type: pointer_type.clone(),
        },
        ComputerAction::Clipboard { text } => ProviderAction::Clipboard { text: text.clone() },
        ComputerAction::Key { key, modifiers } => ProviderAction::Key {
            key: key.clone(),
            modifiers: modifiers.clone(),
        },
        ComputerAction::Scroll {
            direction,
            amount,
            x,
            y,
        } => ProviderAction::Scroll {
            direction: direction.clone(),
            amount: Some(*amount),
            x: *x,
            y: *y,
        },
        ComputerAction::Wait { ms } => ProviderAction::Wait { ms: *ms },
        ComputerAction::Focus { application, uri } => ProviderAction::Focus {
            application: application.clone(),
            uri: uri.clone(),
        },
        ComputerAction::Open { path } => ProviderAction::Open { path: path.clone() },
    }
}

fn offer_for(name: &'static str) -> super::registry::OfferFn {
    Arc::new(move |ctx: &RunToolContext| {
        if ctx.graphical_tools_allowed
            && ctx.computer.is_some()
            && !ctx.disabled_tools.contains(name)
        {
            Offer::Offered
        } else {
            Offer::Hidden
        }
    })
}

/// Register the screen tools (T18-1: offered only
/// when graphical tools are allowed for the run;
/// texts and schemas are TS's
/// `builtin-computer.tool-definition.ts` word for word).
pub fn register(registrar: &mut super::registry::ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::read_only(
            "computer_observe",
            "Capture the current screen of this bot's computer. Returns frame metadata and an image. Observe before coordinate-based actions and whenever another actor may have changed the desktop.",
            Arc::new(|ctx, call| Box::pin(observe::computer_observe(ctx, call))),
        );
        spec.input_schema = serde_json::json!({ "type": "object", "properties": {} });
        spec.order = super::registry::ToolOrder::Sequential;
        spec.offer = offer_for("computer_observe");
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "computer_act",
            "Perform up to 24 ordered desktop actions on this bot's computer and return the resulting screen. Batch only predictable actions; stop before an outcome you need to inspect. Action kinds: click, move, down, up, type, key, scroll, wait, focus (raises the application's window, launching it if absent). Scroll turns the wheel at x,y; put them on the area to scroll, as for a click. Without them it scrolls wherever the pointer is. Direction up, down, left or right; amount 1-20 wheel notches, default 3.",
            Arc::new(|ctx, call| Box::pin(act::computer_act(ctx, call))),
        );
        spec.input_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "actions": {
                    "type": "array",
                    "items": {
                        "oneOf": [
                            {
                                "type": "object",
                                "properties": {
                                    "kind": { "type": "string", "enum": ["focus"] },
                                    "application": { "type": "string", "minLength": 1, "pattern": "\\S" },
                                    "uri": { "type": "string" },
                                },
                                "required": ["kind", "application"],
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "kind": {
                                        "type": "string",
                                        "enum": ["click", "move", "down", "up", "type", "key", "scroll", "wait"],
                                    },
                                    "x": { "type": "number" },
                                    "y": { "type": "number" },
                                    "button": { "type": "string", "enum": ["left", "right"] },
                                    "double": { "type": "boolean" },
                                    "text": { "type": "string" },
                                    "key": { "type": "string" },
                                    "modifiers": { "type": "array", "items": { "type": "string" } },
                                    "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                                    "amount": { "type": "number" },
                                    "ms": { "type": "number" },
                                    "application": { "type": "string" },
                                    "uri": { "type": "string" },
                                },
                                "required": ["kind"],
                            },
                        ],
                    },
                },
                "observe": { "type": "boolean" },
                "settle_ms": { "type": "number" },
            },
            "required": ["actions"],
        });
        spec.order = super::registry::ToolOrder::Sequential;
        spec.prepare = Some(super::pay_click::prepare("computer_act"));
        spec.offer = offer_for("computer_act");
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "open_path",
            "Open a workspace file or an http(s) URL in its default graphical application on this bot's computer and return the resulting screen.",
            Arc::new(|ctx, call| Box::pin(open::open_path(ctx, call))),
        );
        spec.input_schema = serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
        });
        spec.order = super::registry::ToolOrder::Sequential;
        spec.offer = offer_for("open_path");
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "launch_app",
            "Launch an installed graphical application on this bot's computer, or raise its window if already open; optionally with a URI. Returns the resulting screen.",
            Arc::new(|ctx, call| Box::pin(open::launch_app(ctx, call))),
        );
        spec.input_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "application": { "type": "string" },
                "uri": { "type": "string" },
            },
            "required": ["application"],
        });
        spec.order = super::registry::ToolOrder::Sequential;
        spec.offer = offer_for("launch_app");
        spec
    });
    mode::register_modes(registrar);
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "request_takeover",
            "Ask the user to take over the computer screen for CAPTCHA, payment, passkeys, or other protected input request_secret cannot take. Never ask the user to paste protected values in chat.",
            Arc::new(|ctx, call| Box::pin(takeover::request_takeover(ctx, call))),
        );
        spec.input_schema = serde_json::json!({
            "type": "object",
            "properties": { "reason": { "type": "string" } },
            "required": ["reason"],
        });
        spec.order = super::registry::ToolOrder::Sequential;
        spec.offer = offer_for("request_takeover");
        spec
    });
}
