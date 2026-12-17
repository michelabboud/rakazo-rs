//! The `update_preferences` tool (ACC-23): read or
//! change the run person's chat preferences, time
//! zone, and product-email subscription. TS source:
//! `run-tools-preferences.ts`; name, description, and
//! schema word for word from
//! `builtin-fleet.tool-definition.ts`.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_db::account_preferences::{LabsChange, PreferencePatch};
use rakazo_db::queue::Job;

use super::context::{RunToolContext, ToolDeps};
use super::registry::{Offer, ToolRegistrar, ToolSpec};
use super::reply::{ToolCall, ToolError, ToolReply};

const DESCRIPTION: &str = "Read or change the user's app preferences. Change only what the user asks. Omit fields to read. A null result for a chat preference means there is no account override. Use update_bot for the agent's own model. Email, password, sign-in, billing and deletion require the app's settings.";

const ALLOWED_KEYS: [&str; 4] = [
    "timezone",
    "marketingEmails",
    "composerModelPicker",
    "streamReplies",
];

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

#[derive(Debug)]
struct Parsed {
    timezone: Option<String>,
    patch: PreferencePatch,
    changes_chat: bool,
}

/// Parse and validate the arguments (P2); unknown
/// keys read as one `Unsupported account preferences`
/// sentence, other problems as zod's `<path>: <msg>`.
fn parse(args: &Value) -> Result<Parsed, String> {
    let Some(object) = args.as_object() else {
        return Err(format!(
            "input: Invalid input: expected object, received {}",
            received(args)
        ));
    };
    let mut issues: Vec<String> = Vec::new();
    let unknown: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| !ALLOWED_KEYS.contains(key))
        .collect();
    if !unknown.is_empty() {
        issues.push(format!(
            "Unsupported account preferences: {}.",
            unknown.join(", ")
        ));
    }
    let mut timezone = None;
    match object.get("timezone") {
        None => {}
        Some(Value::String(value)) => {
            let len = value.encode_utf16().count();
            if len == 0 {
                issues.push("timezone: Too small: expected string to have >=1 characters".to_owned());
            } else if len > 64 {
                issues.push("timezone: Too big: expected string to have <=64 characters".to_owned());
            } else if value.starts_with(['+', '-'])
                || !rakazo_core::primitives::time::is_valid_iana_timezone(value)
            {
                issues.push("timezone: Unknown timezone".to_owned());
            } else {
                timezone = Some(value.clone());
            }
        }
        Some(other) => issues.push(format!(
            "timezone: Invalid input: expected string, received {}",
            received(other)
        )),
    }
    let mut marketing_emails = None;
    match object.get("marketingEmails") {
        None => {}
        Some(Value::Bool(value)) => marketing_emails = Some(*value),
        Some(other) => issues.push(format!(
            "marketingEmails: Invalid input: expected boolean, received {}",
            received(other)
        )),
    }
    let mut bool_field = |key: &str| match object.get(key) {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(other) => {
            issues.push(format!(
                "{key}: Invalid input: expected boolean, received {}",
                received(other)
            ));
            None
        }
    };
    let composer_model_picker = bool_field("composerModelPicker");
    let stream_replies = bool_field("streamReplies");
    if !issues.is_empty() {
        return Err(issues.join(" "));
    }
    let changes_chat = composer_model_picker.is_some() || stream_replies.is_some();
    Ok(Parsed {
        timezone,
        patch: PreferencePatch {
            composer_model_picker,
            stream_replies,
            marketing_email_opt_out_at: marketing_emails
                .map(|subscribed| (!subscribed).then(Utc::now)),
            ..PreferencePatch::default()
        },
        changes_chat,
    })
}

/// Announce a time-zone move (the API's `announce_zone_move`
/// twin): a Routines signal per affected space, then a
/// `routine.wakeup` job per moved routine.
async fn announce_zone_move(ctx: &RunToolContext, moved: &rakazo_db::account_timezone::ZoneMove) {
    for space_id in &moved.space_ids {
        rakazo_db::space_changes::publish(
            &ctx.deps.pool,
            space_id,
            SpaceChangeKind::Routines,
        )
        .await;
    }
    if moved.wake.is_empty() {
        return;
    }
    let queue = rakazo_db::PgJobQueue::new(ctx.deps.pool.clone());
    for (routine_id, next_ms) in &moved.wake {
        let scheduled_for = DateTime::<Utc>::from_timestamp_millis(*next_ms)
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
            .unwrap_or_default();
        let job = Job {
            name: "routine.wakeup".to_owned(),
            payload: json!({ "routineId": routine_id, "scheduledFor": scheduled_for }),
            queue_name: None,
            available_at: DateTime::<Utc>::from_timestamp_millis(*next_ms),
            max_attempts: None,
            replace_key: Some(format!("routine:{routine_id}")),
        };
        if let Err(error) = queue.enqueue(&job).await {
            tracing::error!(routine_id, %error, "timezone move wakeup enqueue");
        }
    }
}

async fn update_preferences(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    // P1: only in a run its owner started (the offer
    // already hides the tool elsewhere; this is the
    // handler's own guard, as in TS).
    if !ctx.source.owner_started() {
        return Err(ToolError::Failed(
            "Account preferences change only in a chat the user started.".to_owned(),
        ));
    }
    let parsed = parse(&call.args).map_err(ToolError::Failed)?;
    let write = parsed.timezone.is_some() || !parsed.patch.is_empty();
    if write && ctx.is_subagent_execution(&call.execution_id) {
        return Err(ToolError::Failed(
            "Helpers cannot change account preferences.".to_owned(),
        ));
    }
    let storage = |error: rakazo_db::error::DbError| {
        tracing::warn!(error = %error, "preferences save failed");
        ToolError::Storage
    };
    if let Some(timezone) = &parsed.timezone {
        // P4: the zone and the other fields save in one
        // transaction, so routines that follow the zone move.
        let moved = rakazo_db::account_timezone::change_timezone(
            &ctx.deps.pool,
            &ctx.run.user_id,
            Some(timezone),
            &parsed.patch,
            &LabsChange::None,
            Utc::now().timestamp_millis(),
        )
        .await
        .map_err(storage)?;
        announce_zone_move(&ctx, &moved).await;
    } else if write {
        rakazo_db::account_preferences::save_patch(
            &ctx.deps.pool,
            &ctx.run.user_id,
            &parsed.patch,
            &LabsChange::None,
        )
        .await
        .map_err(storage)?;
    }
    let row = rakazo_db::account_preferences::load_account(&ctx.deps.pool, &ctx.run.user_id)
        .await
        .map_err(storage)?
        .ok_or(ToolError::Storage)?;
    if parsed.changes_chat {
        rakazo_db::space_changes::publish(
            &ctx.deps.pool,
            &rakazo_db::space_changes::preferences_scope(&ctx.run.user_id),
            SpaceChangeKind::Preferences,
        )
        .await;
    }
    Ok(ToolReply::new(json!({
        "timezone": row.timezone,
        "marketingEmails": row.marketing_email_opt_out_at.is_none(),
        "composerModelPicker": row.composer_model_picker,
        "streamReplies": row.stream_replies,
    })))
}

/// Register `update_preferences`.
pub fn register(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "update_preferences",
            DESCRIPTION,
            Arc::new(|ctx, call| Box::pin(update_preferences(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "timezone": {
                    "type": "string",
                    "description": "IANA timezone, e.g. \"America/New_York\".",
                },
                "marketingEmails": {
                    "type": "boolean",
                    "description": "false unsubscribes from Rakazo's product emails; true resubscribes.",
                },
                "composerModelPicker": {
                    "type": "boolean",
                    "description": "Enable inline model switching in the chat composer.",
                },
                "streamReplies": {
                    "type": "boolean",
                    "description": "Show replies as they are written.",
                },
            },
            "additionalProperties": false,
        });
        // P7: a settings change — the gate reviews it
        // when the run read outside text.
        spec.prepare = Some(Arc::new(|_ctx, mut prepared| {
            Box::pin(async move {
                prepared.settings_change = true;
                Ok(prepared)
            })
        }));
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
    fn parses_read_and_writes() {
        let read = parse(&json!({})).unwrap();
        assert!(read.timezone.is_none() && read.patch.is_empty() && !read.changes_chat);
        let write = parse(&json!({
            "timezone": "Asia/Tokyo",
            "marketingEmails": false,
            "streamReplies": true,
        }))
        .unwrap();
        assert_eq!(write.timezone.as_deref(), Some("Asia/Tokyo"));
        assert!(write.patch.marketing_email_opt_out_at.is_some_and(|at| at.is_some()));
        assert!(write.changes_chat);
        let resubscribe = parse(&json!({ "marketingEmails": true })).unwrap();
        assert!(resubscribe.patch.marketing_email_opt_out_at == Some(None));
    }

    #[test]
    fn rejects_unknown_keys_and_bad_values() {
        assert_eq!(
            parse(&json!({ "email": "a@b.c" })).unwrap_err(),
            "Unsupported account preferences: email."
        );
        assert_eq!(
            parse(&json!({ "timezone": "Mars/Olympus" })).unwrap_err(),
            "timezone: Unknown timezone"
        );
        assert!(parse(&json!({ "timezone": "+05:00" })).is_err());
        assert!(parse(&json!({ "marketingEmails": "yes" })).is_err());
        assert!(parse(&json!({ "streamReplies": 1 })).is_err());
    }
}
