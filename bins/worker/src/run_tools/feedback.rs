//! The `feedback` tool (ACC-23): file a bug report
//! or product feedback for the run's person, with a
//! receipt message in the chat unless the run is a
//! background one. TS source:
//! `run-tools-feedback.ts`; names, description, and
//! schema word for word from
//! `builtin-fleet.tool-definition.ts`.

use std::sync::Arc;

use chrono::Utc;
use serde_json::{Value, json};

use rakazo_contracts::bots_builtin::{FEEDBACK_DESCRIPTION_MAX_LENGTH, FEEDBACK_KINDS};
use rakazo_db::run_history::{NewMessage, Role};

use super::context::{RunToolContext, ToolDeps};
use super::post::history_error;
use super::registry::{Offer, ToolRegistrar, ToolSpec};
use super::reply::{ToolError, ToolReply};

const DESCRIPTION: &str = "Send a bug report or product feedback about Rakazo to the people who run this server. Only when the user asks you to report something. Describe what happened and what was expected in general terms; leave out names, contact details, message text, credentials and other personal details. The report already identifies this chat, bot and run.";

/// Reports one person may file per hour (F2).
const REPORTS_PER_HOUR: i64 = 5;

fn received(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Parse and validate the arguments (F1); issues read
/// as zod's (`<path>: <message>`, `input` for the
/// whole object), joined by a space.
fn parse(args: &Value) -> Result<(String, String), String> {
    let Some(object) = args.as_object() else {
        return Err(format!(
            "input: Invalid input: expected object, received {}",
            received(args)
        ));
    };
    let mut issues: Vec<String> = Vec::new();
    let kind = match object.get("kind") {
        None => {
            issues.push("kind: Invalid input: expected string, received undefined".to_owned());
            String::new()
        }
        Some(Value::String(value)) if FEEDBACK_KINDS.contains(&value.as_str()) => value.clone(),
        Some(Value::String(_)) => {
            issues.push(
                "kind: Invalid option: expected one of \"bug\"|\"feedback\"".to_owned(),
            );
            String::new()
        }
        Some(other) => {
            issues.push(format!(
                "kind: Invalid input: expected string, received {}",
                received(other)
            ));
            String::new()
        }
    };
    let description = match object.get("description") {
        None => {
            issues
                .push("description: Invalid input: expected string, received undefined".to_owned());
            String::new()
        }
        Some(Value::String(value)) => {
            let trimmed = value.trim().to_owned();
            let len = utf16_len(&trimmed);
            if len == 0 {
                issues.push(
                    "description: Too small: expected string to have >=1 characters".to_owned(),
                );
            } else if len > FEEDBACK_DESCRIPTION_MAX_LENGTH {
                issues.push(format!(
                    "description: Too big: expected string to have <={} characters",
                    FEEDBACK_DESCRIPTION_MAX_LENGTH
                ));
            }
            trimmed
        }
        Some(other) => {
            issues.push(format!(
                "description: Invalid input: expected string, received {}",
                received(other)
            ));
            String::new()
        }
    };
    for key in object.keys() {
        if key != "kind" && key != "description" {
            issues.push(format!("input: Unrecognized key: \"{key}\""));
        }
    }
    if issues.is_empty() {
        Ok((kind, description))
    } else {
        Err(issues.join(" "))
    }
}

async fn send_feedback(
    ctx: Arc<RunToolContext>,
    call: super::reply::ToolCall,
) -> Result<ToolReply, ToolError> {
    let (kind, description) = parse(&call.args).map_err(ToolError::Failed)?;
    let redacted = ctx.redact(&description);
    let mut tx = ctx.begin_thread_write(&ctx.run.thread_id).await?;
    let since = Utc::now() - chrono::Duration::hours(1);
    let recent = rakazo_db::feedback_reports::count_recent(&mut tx, &ctx.run.user_id, since)
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "feedback count failed");
            ToolError::Storage
        })?;
    if recent >= REPORTS_PER_HOUR {
        return Err(ToolError::Failed(
            "Too many reports in the last hour. Try again later.".to_owned(),
        ));
    }
    let id = rakazo_db::feedback_reports::insert(
        &mut tx,
        &rakazo_db::feedback_reports::NewFeedbackReport {
            user_id: &ctx.run.user_id,
            space_id: &ctx.run.space_id,
            bot_id: &ctx.run.bot_id,
            thread_id: &ctx.run.thread_id,
            run_id: &ctx.run.run_id,
            kind: &kind,
            description: &redacted,
        },
    )
    .await
    .map_err(|error| {
        tracing::warn!(error = %error, "feedback insert failed");
        ToolError::Storage
    })?;
    let background =
        rakazo_core::runs::run_state::is_background_run_trigger(Some(&ctx.run.trigger));
    let mut event_seq = None;
    if !background {
        let written = rakazo_db::run_history::add_message_in(
            &mut tx,
            ctx.deps.ring.as_ref(),
            &ctx.run_write(),
            &NewMessage {
                role: Role::Bot,
                blocks: vec![json!({
                    "kind": "feedback_receipt",
                    "reportId": id,
                    "reportKind": kind,
                    "description": redacted,
                })],
                tool_history: None,
                mark_unread: Some(ctx.run.trigger != "bot_message"),
                client_nonce: None,
            },
        )
        .await
        .map_err(history_error)?;
        event_seq = written.event_seq;
    }
    tx.commit().await.map_err(|error| {
        tracing::warn!(error = %error, "feedback commit failed");
        ToolError::Storage
    })?;
    if let Some(seq) = event_seq {
        rakazo_db::run_history::notify_thread(&ctx.deps.pool, &ctx.run.thread_id, seq).await;
    }
    Ok(ToolReply::new(json!({ "sent": true, "id": id })))
}

/// Register `feedback`.
pub fn register(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "feedback",
            DESCRIPTION,
            Arc::new(|ctx, call| Box::pin(send_feedback(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "kind": { "type": "string", "enum": FEEDBACK_KINDS },
                "description": {
                    "type": "string",
                    "maxLength": FEEDBACK_DESCRIPTION_MAX_LENGTH,
                    "description": "What went wrong or what the user suggests, without personal details.",
                },
            },
            "required": ["kind", "description"],
            "additionalProperties": false,
        });
        // O1: only in a run its owner started.
        spec.offer = Arc::new(|ctx| {
            if ctx.source.owner_started() {
                Offer::Offered
            } else {
                Offer::Hidden
            }
        });
        spec
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_input() {
        let args = json!({ "kind": "bug", "description": "  It broke.  " });
        assert_eq!(parse(&args).unwrap(), ("bug".to_owned(), "It broke.".to_owned()));
    }

    #[test]
    fn rejects_each_bad_shape() {
        for args in [
            json!({ "kind": "bug" }),
            json!({ "kind": "bug", "description": "   " }),
            json!({ "kind": "praise", "description": "Nice" }),
            json!({ "kind": "bug", "description": "x".repeat(2_001) }),
            json!({ "kind": "bug", "description": "Broken", "email": "a@b.c" }),
            json!({ "kind": 7, "description": "Broken" }),
        ] {
            let error = parse(&args).unwrap_err();
            assert!(!error.is_empty(), "{args} must be rejected");
        }
        let unknown = parse(&json!({ "kind": "bug", "description": "x", "email": "a@b.c" }))
            .unwrap_err();
        assert_eq!(unknown, "input: Unrecognized key: \"email\"");
    }
}
