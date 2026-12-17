//! The interrupted-execution answer: TS
//! `uncertainEffectResult` in
//! `packages/adapters/src/approvals/approval-effect.ts`.
//! Shared by the tool executor (TOOL-1) and saved-turn
//! resume (TOOL-10).

use rakazo_contracts::bots_builtin::FLEET_WRITE_TOOL_NAMES;
use serde_json::{Value, json};

fn argument_given(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(_)) => true,
        Some(Value::Bool(true)) => true,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(_)) => true,
        _ => false,
    }
}

/// What a call whose outcome is unknown answers: the
/// interrupted sentence plus where to verify, by tool.
pub fn uncertain_effect_result(tool_name: &str, args: Option<&Value>) -> Value {
    let verify = if matches!(tool_name, "set_child_bot_model" | "create_child_routine") {
        "Ask the owner to verify the outcome before proposing another change; do not retry automatically."
    } else if FLEET_WRITE_TOOL_NAMES.contains(&tool_name)
        || (tool_name == "update_bot"
            && argument_given(args.and_then(|args| args.get("bot_id"))))
    {
        "Call list_fleet to check whether it happened before retrying."
    } else {
        "Verify the destination before proposing another action."
    };
    json!({
        "error": format!(
            "The earlier {tool_name} execution was interrupted, so its outcome is unknown. \
             It was not replayed to avoid a duplicate side effect. {verify}"
        ),
        "uncertain": true,
    })
}
