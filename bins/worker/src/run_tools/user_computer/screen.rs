//! `user_computer_observe` and `user_computer_act`
//! (ACC-24 Y1–Y6): look at or drive one app on the
//! person's paired computer in the background. TS
//! source: `run-tools-user-computer.ts`
//! (`userComputerObserve`, `userComputerAct`,
//! `userComputerScreen`, `screenToolResult`).

use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Value, json};

use rakazo_adapters::paired_computer::protocol::{BaseFields, HostComputerRequest};
use rakazo_core::computers::host_screen::{
    USER_COMPUTER_ACT_TOOL, USER_COMPUTER_OBSERVE_TOOL, app_name, validate_actions,
};

use super::super::context::{RunToolContext, ToolDeps};
use super::super::registry::{ToolRegistrar, ToolSpec};
use super::super::reply::{ToolCall, ToolError, ToolImage, ToolReply};
use super::{offer_screen, prepare_owner_device, target_device};

const OBSERVE_DESCRIPTION: &str = "Look at one app on the user's own computer without disturbing them: opens it in the background if needed and returns its window as numbered accessibility rows ([N]) and a screenshot. query narrows the rows. Use only when the task needs an app on their computer.";
const ACT_DESCRIPTION: &str = "Act in one app on the user's own computer, in the background, and return its window afterwards. Observe it first. Up to 24 ordered actions: click (element, or x,y in screenshot pixels; button, double), type (text, into element or the focused field), set (value of element: a pop-up's choice, a field's whole text), key (key such as return, tab, escape, up, a; modifiers cmd, shift, option, ctrl), scroll (direction, amount, at element or x,y), menu (path from the menu bar, like [\"File\",\"New\"]; use it instead of shortcuts), wait (ms). Element numbers come from the latest observation of that app.";

fn computer_id_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": 64,
        "description": "Id from user_computer_list. Omit to use the bound computer.",
    })
}

fn base_fields(ctx: &RunToolContext) -> BaseFields {
    BaseFields {
        bot_id: ctx.run.bot_id.clone(),
        run_id: Some(ctx.run.run_id.clone()),
    }
}

async fn last_value(
    mut stream: Pin<Box<dyn futures::Stream<Item = Result<Value, rakazo_adapters::paired_computer::ClientError>> + Send>>,
) -> Result<Value, String> {
    use futures::StreamExt;
    let mut last: Option<Value> = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(value) => last = Some(value),
            Err(error) => return Err(error.to_string()),
        }
    }
    last.ok_or_else(|| "no response".to_owned())
}

/// Y5: only the window's name and size are stored;
/// the rows and screenshot reach the model alone.
/// Seam: the executor callback forwards only the
/// reply value today, so images wait on the
/// callback gaining `AgentToolExecutionResult`.
fn screen_tool_result(ctx: &RunToolContext, observation: &Value, note: &str) -> ToolReply {
    let mut details = serde_json::Map::new();
    details.insert(
        "app".to_owned(),
        observation.get("app").cloned().unwrap_or(Value::Null),
    );
    if let Some(title) = observation.get("title").and_then(Value::as_str)
        && !title.is_empty()
    {
        details.insert("title".to_owned(), Value::String(ctx.redact(title)));
    }
    let image = observation.get("image");
    if let Some(image) = image
        && let Some(width) = image.get("width")
        && let Some(height) = image.get("height")
    {
        details.insert("width".to_owned(), width.clone());
        details.insert("height".to_owned(), height.clone());
    }
    let tree = observation.get("tree").and_then(Value::as_str).unwrap_or("");
    let text = format!(
        "{note}\n{}\n{}",
        Value::Object(details.clone()),
        ctx.redact(tree)
    );
    let mut reply = ToolReply {
        value: Value::String(text),
        images: Vec::new(),
        stored: Some(Value::Object(details)),
        store_effect: true,
        finish: super::super::reply::Finish::Continue,
    };
    if let Some(image) = image
        && let (Some(data), Some(mime)) = (
            image.get("data").and_then(Value::as_str),
            image.get("mimeType").and_then(Value::as_str),
        )
        && let Ok(bytes) =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
    {
        reply.images.push(ToolImage {
            data: bytes,
            mime_type: mime.to_owned(),
        });
    }
    reply
}

async fn screen_call(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
    tool_name: &'static str,
    app: String,
    build: impl FnOnce(&RunToolContext, String) -> HostComputerRequest,
) -> Result<ToolReply, ToolError> {
    if app.is_empty() {
        return Err(ToolError::Failed(
            "app must name an app on the user's computer.".to_owned(),
        ));
    }
    let device = target_device(&ctx, tool_name, &call.args)
        .await
        .map_err(ToolError::Failed)?;
    let owner = ctx.user_computer_owner.clone().expect("target_device needs owner");
    let gateway = ctx.deps.computers.clone().expect("target_device needs gateway");
    let is_act = tool_name == USER_COMPUTER_ACT_TOOL;
    let request = build(&ctx, app);
    let total_actions = if is_act {
        call.args.get("actions").and_then(Value::as_array).map(Vec::len).unwrap_or(0)
    } else {
        0
    };
    let result = async {
        let stream = gateway
            .request(&owner, request, Some(&device.device_id))
            .await
            .map_err(|error| error.to_string())?;
        last_value(stream).await
    }
    .await;
    match result {
        Err(message) => {
            if ctx.signal.is_aborted() {
                Err(ToolError::RunLost)
            } else {
                Err(ToolError::Failed(format!(
                    "The user's computer did not finish: {}",
                    ctx.redact(&message)
                )))
            }
        }
        Ok(value) => {
            if !is_act {
                Ok(screen_tool_result(&ctx, &value, "observed"))
            } else {
                let completed = value.get("completed").and_then(Value::as_i64).unwrap_or(0);
                let stopped = value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(|error| ctx.redact(error));
                let mut note = format!(
                    "completed {completed} of {total_actions} action{}",
                    if total_actions == 1 { "" } else { "s" }
                );
                if let Some(error) = &stopped {
                    note = format!("{note}; stopped: {error}");
                }
                match value.get("observation") {
                    Some(observation) => Ok(screen_tool_result(&ctx, observation, &note)),
                    None => {
                        let mut reply = json!({ "completed": completed });
                        if stopped.is_some() {
                            reply["error"] = Value::String(note);
                        }
                        Ok(ToolReply::new(reply))
                    }
                }
            }
        }
    }
}

async fn observe(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    let app = app_name(call.args.get("app").unwrap_or(&Value::Null));
    let query_text = call
        .args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let query = if query_text.is_empty() { None } else { Some(query_text) };
    screen_call(ctx, call, USER_COMPUTER_OBSERVE_TOOL, app, move |ctx, app| {
        HostComputerRequest::ScreenObserve {
            base: base_fields(ctx),
            app,
            query,
        }
    })
    .await
}

async fn act(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    // Y1: the actions parse first, before any device work.
    let actions_value = call.args.get("actions").cloned().unwrap_or(Value::Null);
    let validated = validate_actions(&actions_value).map_err(ToolError::Failed)?;
    let app = app_name(call.args.get("app").unwrap_or(&Value::Null));
    screen_call(ctx, call, USER_COMPUTER_ACT_TOOL, app, move |ctx, app| {
        HostComputerRequest::ScreenAct {
            base: base_fields(ctx),
            app,
            actions: serde_json::from_value(Value::Array(validated.clone()))
                .expect("validated actions deserialize to protocol actions"),
        }
    })
    .await
}

/// Register the screen tools.
pub fn register(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::effect(
            USER_COMPUTER_OBSERVE_TOOL,
            OBSERVE_DESCRIPTION,
            Arc::new(|ctx, call| Box::pin(observe(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "computerId": computer_id_schema(),
                "app": { "type": "string", "minLength": 1, "maxLength": 200 },
                "query": { "type": "string", "maxLength": 200 },
            },
            "required": ["app"],
        });
        spec.prepare = Some(Arc::new(|ctx, mut prepared| {
            Box::pin(async move {
                prepare_owner_device(&ctx, &mut prepared).await?;
                Ok(prepared)
            })
        }));
        spec.offer = Arc::new(offer_screen);
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::effect(
            USER_COMPUTER_ACT_TOOL,
            ACT_DESCRIPTION,
            Arc::new(|ctx, call| Box::pin(act(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "computerId": computer_id_schema(),
                "app": { "type": "string", "minLength": 1, "maxLength": 200 },
                "actions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 24,
                    "items": {
                        "type": "object",
                        "properties": {
                            "kind": { "type": "string", "enum": ["click", "type", "set", "key", "scroll", "menu", "wait"] },
                            "element": { "type": "integer", "minimum": 0 },
                            "x": { "type": "number" },
                            "y": { "type": "number" },
                            "button": { "type": "string", "enum": ["left", "right"] },
                            "double": { "type": "boolean" },
                            "text": { "type": "string" },
                            "value": { "type": "string" },
                            "key": { "type": "string" },
                            "modifiers": {
                                "type": "array",
                                "items": { "type": "string", "enum": ["cmd", "shift", "option", "ctrl"] },
                            },
                            "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                            "amount": { "type": "integer", "minimum": 1, "maximum": 20 },
                            "path": { "type": "array", "items": { "type": "string" } },
                            "ms": { "type": "integer", "minimum": 0, "maximum": 5000 },
                        },
                        "required": ["kind"],
                    },
                },
            },
            "required": ["app", "actions"],
        });
        spec.prepare = Some(Arc::new(|ctx, mut prepared| {
            Box::pin(async move {
                prepare_owner_device(&ctx, &mut prepared).await?;
                Ok(prepared)
            })
        }));
        spec.offer = Arc::new(offer_screen);
        spec
    });
}
