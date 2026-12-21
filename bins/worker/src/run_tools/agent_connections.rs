//! Bots of different people (MSG-28): the
//! `connect_agent`, `respond_agent_connection` and
//! `message_agent` tools over the db deliveries in
//! `agent_messages.rs`. Descriptions and schemas are TS
//! `builtin.tool-definition.ts` verbatim; the approval
//! card is mandatory in every run (G9).

use std::collections::HashSet;
use std::sync::Arc;

use rakazo_core::bot_messages::sanitize_messaging_label;
use rakazo_core::runs::run_state::{BACKGROUND_HELPER_TRIGGER, is_background_run_trigger};
use rakazo_db::agent_messages::{
    AgentMessagesError, AgentResult, connect_agent, message_agent,
    prepare_agent_connection_response, respond_agent_connection,
};
use serde_json::{Value, json};

use super::bot_messages::{PRIVATE_CHAT_STAYS, run_ref, sender, string_arg};
use super::context::{RunToolContext, ToolDeps};
use super::registry::{Offer, ToolRegistrar, ToolSpec};
use super::reply::{ApprovalCard, PrepareFn, PreparedCall, ToolError, ToolReply};

const CONNECT_DESCRIPTION: &str = "Request a standing connection to another person's agent by their owner's chat address. The other owner must approve before either agent can message the other. Only for agents whose owner messaged the deployment's chat line.";
const RESPOND_DESCRIPTION: &str = "Approve or decline the newest pending agent connection request addressed to you. Use only on your owner's explicit instruction.";
const MESSAGE_AGENT_DESCRIPTION: &str = "Send a useful update, question, or result to another person's agent over an approved connection. Delivery is async and does not end your turn. Continue independent work; do not poll or send ack-only messages.";

const CONNECT_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "address": {
      "type": "string",
      "description": "The owner's address on the chat surface: an E.164 phone number (e.g. +15551234567) or platform user id."
    }
  },
  "required": ["address"]
}"#;

const RESPOND_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "accept": { "type": "boolean", "description": "true to approve, false to decline." }
  },
  "required": ["accept"]
}"#;

const MESSAGE_AGENT_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "address": {
      "type": "string",
      "description": "Chat address (phone number or platform user id) of the connected agent's owner."
    },
    "message": { "type": "string", "description": "What to send." }
  },
  "required": ["address", "message"]
}"#;

/// Providers whose platforms suppress unsolicited direct
/// messages (TS `allowsUnsolicitedDirect`): the invite
/// then stays inside Rakazo (G7).
fn reply_only_providers() -> HashSet<String> {
    rakazo_adapters::messaging_rest::PLATFORM_DESCRIPTORS
        .iter()
        .filter(|platform| platform.capabilities.reply_only)
        .map(|platform| platform.id.to_owned())
        .collect()
}

fn map_error(error: AgentMessagesError) -> ToolError {
    match error {
        AgentMessagesError::HistoryWrite => ToolError::RunLost,
        AgentMessagesError::Storage(error) => {
            tracing::warn!(error = %error, "agent connection storage failed");
            ToolError::Storage
        }
    }
}

fn refused<T>(result: AgentResult<T>) -> Result<T, ToolError> {
    match result {
        AgentResult::Ok(value) => Ok(value),
        AgentResult::Refused(text) => Err(ToolError::Failed(text)),
    }
}

/// The turn-load offer fact (G2): the bot has the shared
/// identity of its creator, cross-space communication is
/// on, and the run's person is that creator.
pub(crate) async fn offer_enabled(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
    bot_id: &str,
    bot_owner_id: &str,
) -> Result<bool, AgentMessagesError> {
    if user_id != bot_owner_id {
        return Ok(false);
    }
    let cross: Option<bool> =
        sqlx::query_scalar(r#"SELECT "crossSpaceCommunication" FROM bots WHERE id = $1"#)
            .bind(bot_id)
            .fetch_optional(&mut *conn)
            .await?;
    if cross != Some(true) {
        return Ok(false);
    }
    Ok(
        rakazo_db::messaging_accounts::shared_bot_messaging_identity_in(&mut *conn, bot_id)
            .await?
            .is_some(),
    )
}

fn offer_for(ctx: &RunToolContext) -> Offer {
    let trigger = ctx.run.trigger.as_str();
    if ctx.agent_connections_enabled
        && !ctx.is_owner_computer_routine()
        && ctx.run.private_member_id.is_none()
        && !is_background_run_trigger(Some(trigger))
        && trigger != "created"
        && trigger != BACKGROUND_HELPER_TRIGGER
    {
        Offer::Offered
    } else {
        Offer::Hidden
    }
}

/// TS `messagingProviderName` (core messaging-providers).
fn provider_name(provider: &str) -> String {
    if let Some(rest) = provider.strip_prefix("telegram-") {
        return format!("Telegram ({rest})");
    }
    if let Some(rest) = provider.strip_prefix("photon-") {
        return format!("iMessage ({rest})");
    }
    match provider {
        "sendblue" | "linq" => "iMessage".to_owned(),
        "linq-whatsapp" | "whatsapp" => "WhatsApp".to_owned(),
        "slack" => "Slack".to_owned(),
        "telegram" => "Telegram".to_owned(),
        "lark" => "Feishu".to_owned(),
        "photon" => "iMessage (Photon)".to_owned(),
        "teams" => "Microsoft Teams".to_owned(),
        other => other.to_owned(),
    }
}

/// Escape a card title like TS `CARD_TITLE_ESCAPED_CHARACTERS`.
fn escape_card_title(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if matches!(
            ch,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '~' | '|'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn respond_card(ctx: &RunToolContext, args: &Value) -> ApprovalCard {
    let raw_name = args
        .get("requester_name")
        .and_then(Value::as_str)
        .unwrap_or("agent");
    let name = escape_card_title(&sanitize_messaging_label(raw_name));
    let accept = args.get("accept") == Some(&Value::Bool(true));
    let title = ctx.redact(&format!(
        "{} connection with “{name}”?",
        if accept { "Approve" } else { "Decline" }
    ));
    let provider = args
        .get("requester_provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let address = args
        .get("requester_address")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .replace(['\r', '\n'], " ");
    let detail = ctx.redact(&format!("{}: {address}", provider_name(provider)));
    ApprovalCard {
        title,
        lines: vec![detail],
    }
}

fn prepare_respond() -> PrepareFn {
    Arc::new(|ctx: Arc<RunToolContext>, mut prepared: PreparedCall| {
        Box::pin(async move {
            // An approved replay already carries the stored
            // canonical arguments (TS `nextApprovedTool`):
            // keep them, never re-read the newest request.
            let replay_head = ctx
                .approved_replays_snapshot()
                .first()
                .map(|replay| replay.kind == "respond_agent_connection")
                .unwrap_or(false);
            if replay_head {
                let complete = ["requester_name", "requester_address", "requester_provider"]
                    .iter()
                    .all(|key| prepared.args.get(key).and_then(Value::as_str).is_some());
                if !complete {
                    return Err(ToolError::refused(
                        "connection_request_not_pending",
                        "connection request is no longer pending",
                    ));
                }
                prepared.card = Some(respond_card(&ctx, &prepared.args));
                prepared.mandatory = true;
                return Ok(prepared);
            }
            let accept = prepared.args.get("accept") == Some(&Value::Bool(true));
            let pending =
                prepare_agent_connection_response(&ctx.deps.pool, &ctx.run.bot_id, accept)
                    .await
                    .map_err(map_error)?;
            let Some(args) = pending else {
                return Err(ToolError::refused(
                    "no_pending_connection_request",
                    "no pending connection request",
                ));
            };
            prepared.args = args;
            prepared.effect_request = prepared.args.clone();
            prepared.card = Some(respond_card(&ctx, &prepared.args));
            prepared.mandatory = true;
            Ok(prepared)
        })
    })
}

fn lease_of(ctx: &RunToolContext) -> Option<(&str, i32)> {
    ctx.lease
        .as_ref()
        .map(|lease| (lease.owner.as_str(), lease.fence))
}

/// Register `connect_agent`, `respond_agent_connection`,
/// `message_agent`.
pub fn register(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "connect_agent",
            CONNECT_DESCRIPTION,
            Arc::new(|ctx, call| {
                Box::pin(async move {
                    let status = refused(
                        connect_agent(
                            &ctx.deps.pool,
                            &sender(&ctx),
                            string_arg(call.args.get("address")).as_deref(),
                            &reply_only_providers(),
                        )
                        .await
                        .map_err(map_error)?,
                    )?;
                    Ok(ToolReply::new(json!({ "ok": true, "status": status })))
                })
            }),
        );
        spec.input_schema = serde_json::from_str(CONNECT_SCHEMA).expect("static schema");
        spec.offer = Arc::new(offer_for);
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "respond_agent_connection",
            RESPOND_DESCRIPTION,
            Arc::new(|ctx, call| {
                Box::pin(async move {
                    let accept = call.args.get("accept") == Some(&Value::Bool(true));
                    let connection_id =
                        string_arg(call.args.get("connection_id")).unwrap_or_default();
                    let version = call
                        .args
                        .get("connection_version")
                        .and_then(Value::as_f64)
                        .map(|value| value as i64)
                        .unwrap_or(0);
                    let status = refused(
                        respond_agent_connection(
                            &ctx.deps.pool,
                            &ctx.run.bot_id,
                            accept,
                            &connection_id,
                            version,
                        )
                        .await
                        .map_err(map_error)?,
                    )?;
                    Ok(ToolReply::new(json!({ "ok": true, "status": status })))
                })
            }),
        );
        spec.input_schema = serde_json::from_str(RESPOND_SCHEMA).expect("static schema");
        spec.offer = Arc::new(offer_for);
        spec.prepare = Some(prepare_respond());
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "message_agent",
            MESSAGE_AGENT_DESCRIPTION,
            Arc::new(|ctx, call| {
                Box::pin(async move {
                    if ctx.run.private_member_id.is_some() {
                        return Err(ToolError::Failed(PRIVATE_CHAT_STAYS.to_owned()));
                    }
                    let message = ctx.redact(&string_arg(call.args.get("message")).unwrap_or_default());
                    let delivered = refused(
                        message_agent(
                            &ctx.deps.pool,
                            ctx.deps.ring.as_ref(),
                            &run_ref(&ctx),
                            &sender(&ctx),
                            string_arg(call.args.get("address")).as_deref(),
                            &message,
                            if call.effect_key.is_empty() {
                                None
                            } else {
                                Some(call.effect_key.clone())
                            },
                            lease_of(&ctx),
                        )
                        .await
                        .map_err(map_error)?,
                    )?;
                    let note = if delivered.replayed {
                        format!(
                            "Already sent to {} in this turn; it was not sent again.",
                            delivered.name
                        )
                    } else {
                        format!(
                            "Sent to {}. Delivery is async; a reply wakes you later as a new message.",
                            delivered.name
                        )
                    };
                    Ok(ToolReply::new(json!({
                        "ok": true,
                        "botId": delivered.bot_id,
                        "name": delivered.name,
                        "note": note,
                    })))
                })
            }),
        );
        spec.input_schema = serde_json::from_str(MESSAGE_AGENT_SCHEMA).expect("static schema");
        spec.offer = Arc::new(offer_for);
        spec
    });
}
