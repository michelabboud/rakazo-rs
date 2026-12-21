//! Bots writing to other bots and into groups (MSG-27):
//! the `message_bot`, `handoff_to_bot` and `post_to_group`
//! tools over the db deliveries. Workspace file reading
//! for the sender's own computer is not on main yet, so a
//! non-empty `files` is refused before anything is sent
//! (the plan's open point); every other path is TS
//! `run-tools-messaging.ts` verbatim.

use std::sync::Arc;

use rakazo_contracts::threads_attachments::ATTACHMENT_MAX_COUNT;
use rakazo_contracts::threads_message_blocks::BotMessageIntent;
use rakazo_core::bot_messages::{BOT_MESSAGE_TOO_LONG, utf16_len};
use rakazo_db::bot_messages::{
    BotMessageOutcome, BotMessagesError, BotRunRef, BotSender, MessageBotInput,
    group_handoff::{HandoffInput, handoff_to_group_bot},
    group_post::{
        PostGroupRef, PostToGroupInput, find_postable_group as db_find_postable_group,
        post_to_group as db_post_to_group,
    },
    message_bot,
};
use serde_json::{Value, json};

use super::context::{RunToolContext, ToolDeps};
use super::registry::{Offer, ToolRegistrar, ToolSpec};
use super::reply::{ToolCall, ToolError, ToolReply};

const MESSAGE_BOT_DESCRIPTION: &str = "Send an update, question or result to another of the user's bots. Only this tool delivers it: a message written in your reply, such as \"[to Comms] …\", never reaches them. Delivery is async, so keep working; send no acknowledgements or repeats.";
const HANDOFF_DESCRIPTION: &str = "Transfer a genuinely distinct next stage to another current group member, or return a completed stage to the member that handed it to you when that member is coordinating the work. In a group, stay in that group. Outside a group, supply group_id from your groups list to coordinate there. Appends a visible handoff and starts that bot asynchronously. Never hand back unfinished work; otherwise post results in the shared thread.";
const POST_DESCRIPTION: &str = "Post a message as yourself in one of your groups. Wakes no member; use handoff_to_bot for that.";

pub(super) const PRIVATE_CHAT_STAYS: &str = "This is a member's private chat, so nothing from it goes to a group, another bot in a group, or a connected agent. Nothing was sent.";
const FILES_NOT_YET: &str = "files can't be sent yet. Nothing was sent.";
const FILES_NOT_YET_POSTED: &str = "files can't be sent yet. Nothing was posted.";

/// TS `String(args.x)` for the scalar shapes a model sends.
pub(super) fn string_arg(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(Value::Bool(flag)) => Some(flag.to_string()),
        _ => None,
    }
}

fn raw_message(args: &Value) -> String {
    string_arg(args.get("message")).unwrap_or_default()
}

/// TS `messageError`: redact, then the required/length
/// checks, before any file is read or copied.
fn message_error(ctx: &RunToolContext, args: &Value) -> Result<String, ToolError> {
    let text = ctx.redact(&raw_message(args));
    if text.trim().is_empty() {
        return Err(ToolError::Failed("message is required".to_owned()));
    }
    if utf16_len(text.trim()) > rakazo_core::bot_messages::BOT_MESSAGE_MAX_LENGTH {
        return Err(ToolError::Failed(BOT_MESSAGE_TOO_LONG.to_owned()));
    }
    Ok(text)
}

/// TS `filePaths`: the `files` argument as distinct paths,
/// or why it can't be used.
fn file_paths(args: &Value) -> Result<Vec<String>, ToolError> {
    let raw = match args.get("files") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(raw) => raw,
    };
    let Some(items) = raw.as_array() else {
        return Err(ToolError::Failed("files must be a list of file paths".to_owned()));
    };
    let mut paths: Vec<String> = Vec::new();
    for item in items {
        let Some(text) = item.as_str().filter(|text| !text.trim().is_empty()) else {
            return Err(ToolError::Failed("files must be a list of file paths".to_owned()));
        };
        let trimmed = text.trim().to_owned();
        if !paths.contains(&trimmed) {
            paths.push(trimmed);
        }
    }
    if paths.len() > ATTACHMENT_MAX_COUNT {
        return Err(ToolError::Failed(format!(
            "send at most {ATTACHMENT_MAX_COUNT} files; zip the rest into one file"
        )));
    }
    Ok(paths)
}

pub(super) fn run_ref(ctx: &RunToolContext) -> BotRunRef {
    BotRunRef {
        id: ctx.run.run_id.clone(),
        space_id: ctx.run.space_id.clone(),
        thread_id: ctx.run.thread_id.clone(),
        bot_id: ctx.run.bot_id.clone(),
        user_id: ctx.run.user_id.clone(),
        source_message_id: ctx.run.source_message_id.clone(),
    }
}

pub(super) fn sender(ctx: &RunToolContext) -> BotSender {
    BotSender {
        id: ctx.run.bot_id.clone(),
        name: ctx.run.bot_name.clone(),
    }
}

fn lease_of(ctx: &RunToolContext) -> Option<(&str, i32)> {
    ctx.lease.as_ref().map(|lease| (lease.owner.as_str(), lease.fence))
}

fn map_error(error: BotMessagesError) -> ToolError {
    match error {
        BotMessagesError::HistoryWrite => ToolError::RunLost,
        BotMessagesError::Storage(error) => {
            tracing::warn!(error = %error, "bot message delivery storage failed");
            ToolError::Storage
        }
    }
}

fn intent_arg(args: &Value) -> Option<BotMessageIntent> {
    args.get("intent").and_then(Value::as_str).and_then(|raw| {
        serde_json::from_value(Value::String(raw.to_owned())).ok()
    })
}

fn delivery_key(call: &ToolCall) -> Option<String> {
    if call.effect_key.is_empty() {
        None
    } else {
        Some(call.effect_key.clone())
    }
}

fn is_background(ctx: &RunToolContext) -> bool {
    rakazo_core::runs::run_state::is_background_run_trigger(Some(&ctx.run.trigger))
}

fn handoff_offered(ctx: &RunToolContext) -> bool {
    !is_background(ctx)
        && ctx.run.private_member_id.is_none()
        && !ctx.group_reply_optional
}

const MESSAGE_BOT_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "bot_id": { "type": "string", "description": "Target bot id from your teammate list." },
    "confirm_name": { "type": "string", "description": "Target's exact name, if no bot_id." },
    "message": { "type": "string", "description": "Send code, logs and long content as files." },
    "files": {
      "type": "array",
      "items": { "type": "string" },
      "maxItems": 4,
      "description": "Paths on your computer to send, never their contents. A bot with its own computer gets copies, so zip folders for it."
    },
    "intent": {
      "type": "string",
      "enum": ["request", "result", "question", "status", "fyi"],
      "description": "What the recipient should do with it. Defaults to request."
    }
  },
  "required": ["message"]
}"#;

const HANDOFF_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "group_id": {
      "type": "string",
      "description": "Explicit destination from your groups list; required outside a group, omitted in a group."
    },
    "bot_id": { "type": "string", "description": "Target member bot id." },
    "confirm_name": {
      "type": "string",
      "description": "Exact name of the target member when bot_id is omitted."
    },
    "message": {
      "type": "string",
      "description": "What the receiving bot should do next. Send code, logs or other long content as files instead."
    },
    "files": {
      "type": "array",
      "items": { "type": "string" },
      "maxItems": 4,
      "description": "Paths of files or folders on your computer to send with it. A bot on your computer reads them in place; one with its own computer gets copies, so zip a folder for it. Never paste file contents into message."
    }
  },
  "required": ["message"]
}"#;

const POST_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "group_id": { "type": "string", "description": "Group id from your groups list." },
    "group_name": { "type": "string", "description": "Exact group name, if no group_id." },
    "message": { "type": "string", "description": "Send code, logs and long content as files." },
    "files": {
      "type": "array",
      "items": { "type": "string" },
      "maxItems": 4,
      "description": "Paths on your computer to attach, never their contents. Zip folders."
    }
  },
  "required": ["message"]
}"#;

/// Register `message_bot`, `handoff_to_bot`, `post_to_group`.
pub fn register(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "message_bot",
            MESSAGE_BOT_DESCRIPTION,
            Arc::new(|ctx, call| {
                Box::pin(async move {
                    let message = message_error(&ctx, &call.args)?;
                    let paths = file_paths(&call.args)?;
                    if !paths.is_empty() {
                        return Err(ToolError::Failed(FILES_NOT_YET.to_owned()));
                    }
                    let input = MessageBotInput {
                        bot_id: string_arg(call.args.get("bot_id")),
                        confirm_name: string_arg(call.args.get("confirm_name")),
                        message,
                        intent: intent_arg(&call.args),
                        delivery_key: delivery_key(&call),
                        files: Vec::new(),
                        has_shared_files: false,
                    };
                    let outcome: BotMessageOutcome = message_bot(
                        &ctx.deps.pool,
                        ctx.deps.ring.as_ref(),
                        &run_ref(&ctx),
                        &sender(&ctx),
                        &input,
                        None,
                        false,
                        lease_of(&ctx),
                    )
                    .await
                    .map_err(map_error)?;
                    if !outcome.ok {
                        return Err(ToolError::Failed(
                            outcome.error.unwrap_or_else(|| "message_bot failed".to_owned()),
                        ));
                    }
                    Ok(ToolReply::new(json!({
                        "ok": true,
                        "botId": outcome.bot_id,
                        "name": outcome.name,
                        "note": outcome.note,
                    })))
                })
            }),
        );
        spec.input_schema = serde_json::from_str(MESSAGE_BOT_SCHEMA).expect("static schema");
        spec.offer = Arc::new(|ctx| {
            if ctx.run.group_id.is_some() {
                let reason = if handoff_offered(ctx) {
                    "message_bot is not available in group threads. Use handoff_to_bot with the group_id and the member's bot_id instead."
                } else {
                    "message_bot is not available in group threads."
                };
                return Offer::Unavailable(reason.to_owned());
            }
            if is_background(ctx) {
                return Offer::Unavailable(
                    "message_bot is not available in a background run.".to_owned(),
                );
            }
            if !ctx.has_teammates {
                return Offer::Hidden;
            }
            Offer::Offered
        });
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "handoff_to_bot",
            HANDOFF_DESCRIPTION,
            Arc::new(|ctx, call| {
                Box::pin(async move {
                    if ctx.run.private_member_id.is_some() {
                        return Err(ToolError::Failed(PRIVATE_CHAT_STAYS.to_owned()));
                    }
                    let raw_group = string_arg(call.args.get("group_id"));
                    let group_id = match raw_group.as_deref() {
                        Some(text) if !text.is_empty() => text.trim().to_owned(),
                        _ => ctx.run.group_id.clone().unwrap_or_default(),
                    };
                    if group_id.is_empty() {
                        return Err(ToolError::Failed(
                            "group_id is required outside a group chat".to_owned(),
                        ));
                    }
                    let message = message_error(&ctx, &call.args)?;
                    let paths = file_paths(&call.args)?;
                    if !paths.is_empty() {
                        return Err(ToolError::Failed(FILES_NOT_YET.to_owned()));
                    }
                    let input = HandoffInput {
                        bot_id: string_arg(call.args.get("bot_id")),
                        confirm_name: string_arg(call.args.get("confirm_name")),
                        message,
                        delivery_key: delivery_key(&call),
                        files: Vec::new(),
                    };
                    let outcome = handoff_to_group_bot(
                        &ctx.deps.pool,
                        ctx.deps.ring.as_ref(),
                        &run_ref(&ctx),
                        &group_id,
                        &input,
                        lease_of(&ctx),
                    )
                    .await
                    .map_err(map_error)?;
                    if !outcome.ok {
                        return Err(ToolError::Failed(
                            outcome.error.unwrap_or_else(|| "handoff failed".to_owned()),
                        ));
                    }
                    if ctx.run.group_id.is_some() {
                        ctx.state.hand_off();
                    }
                    Ok(ToolReply::new(json!({
                        "ok": true,
                        "botId": outcome.bot_id,
                        "runId": outcome.run_id,
                        "groupId": outcome.group_id,
                        "groupName": outcome.group_name,
                        "note": outcome.note,
                    })))
                })
            }),
        );
        spec.input_schema = serde_json::from_str(HANDOFF_SCHEMA).expect("static schema");
        spec.offer = Arc::new(|ctx| {
            if ctx.group_reply_optional {
                return Offer::Unavailable(
                    "handoff_to_bot is turned off for this bot.".to_owned(),
                );
            }
            if is_background(ctx) {
                return Offer::Unavailable(
                    "handoff_to_bot is not available in a background run.".to_owned(),
                );
            }
            if ctx.run.private_member_id.is_some() {
                return Offer::Hidden;
            }
            Offer::Offered
        });
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "post_to_group",
            POST_DESCRIPTION,
            Arc::new(|ctx, call| {
                Box::pin(async move {
                    if ctx.run.private_member_id.is_some() {
                        return Err(ToolError::Failed(PRIVATE_CHAT_STAYS.to_owned()));
                    }
                    let text = message_error(&ctx, &call.args)?;
                    let reference = PostGroupRef {
                        group_id: string_arg(call.args.get("group_id"))
                            .filter(|text| !text.is_empty())
                            .map(|text| text.trim().to_owned()),
                        group_name: string_arg(call.args.get("group_name"))
                            .filter(|text| !text.is_empty())
                            .map(|text| text.trim().to_owned()),
                    };
                    let group = match db_find_postable_group(
                        &ctx.deps.pool,
                        &run_ref(&ctx),
                        &reference,
                    )
                    .await
                    .map_err(map_error)?
                    {
                        Ok(group) => group,
                        Err(error) => {
                            return Err(ToolError::Failed(format!(
                                "{error}. Nothing was posted."
                            )))
                        }
                    };
                    let paths = file_paths(&call.args)?;
                    if paths.iter().any(|path| ctx.redact(path) != *path) {
                        return Err(ToolError::Failed(
                            "one of the paths can't be shared. Nothing was posted.".to_owned(),
                        ));
                    }
                    if !paths.is_empty() {
                        return Err(ToolError::Failed(FILES_NOT_YET_POSTED.to_owned()));
                    }
                    let input = PostToGroupInput {
                        message: text,
                        delivery_key: delivery_key(&call),
                        files: Vec::new(),
                    };
                    let outcome = db_post_to_group(
                        &ctx.deps.pool,
                        ctx.deps.ring.as_ref(),
                        &run_ref(&ctx),
                        &group,
                        &input,
                        lease_of(&ctx),
                    )
                    .await
                    .map_err(map_error)?;
                    if !outcome.ok {
                        return Err(ToolError::Failed(format!(
                            "{}. Nothing was posted.",
                            outcome.error.unwrap_or_else(|| "post failed".to_owned())
                        )));
                    }
                    Ok(ToolReply::new(json!({
                        "ok": true,
                        "group": outcome.group,
                        "messageId": outcome.message_id,
                        "note": outcome.note,
                    })))
                })
            }),
        );
        spec.input_schema = serde_json::from_str(POST_SCHEMA).expect("static schema");
        spec.offer = Arc::new(|ctx| {
            if is_background(ctx) {
                return Offer::Unavailable(
                    "post_to_group is not available in a background run.".to_owned(),
                );
            }
            if ctx.run.private_member_id.is_some() {
                return Offer::Hidden;
            }
            if !ctx.has_groups {
                return Offer::Hidden;
            }
            Offer::Offered
        });
        spec
    });
}
