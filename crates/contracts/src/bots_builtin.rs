//! TS source: ~/projects/rakazo/packages/contracts/src/bots/builtin-tools.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use validator::ValidationError;

/// Fleet management tools. Only `list_fleet` is read-only.
pub const FLEET_TOOL_NAMES: [&str; 7] = [
    "list_fleet",
    "create_group",
    "update_group",
    "organize_bot",
    "set_child_instructions",
    "set_child_bot_model",
    "create_child_routine",
];

/// TS `FLEET_WRITE_TOOL_NAMES` (fleet tools minus read-only `list_fleet`).
pub const FLEET_WRITE_TOOL_NAMES: [&str; 6] = [
    "create_group",
    "update_group",
    "organize_bot",
    "set_child_instructions",
    "set_child_bot_model",
    "create_child_routine",
];

/// What a feedback report is about.
pub const FEEDBACK_KINDS: [&str; 2] = ["bug", "feedback"];
pub const FEEDBACK_DESCRIPTION_MAX_LENGTH: usize = 2_000;

/// TS `FEEDBACK_KINDS` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackKind {
    Bug,
    Feedback,
}

/// Built-in tool names a bot may disable (TS `BUILTIN_TOOL_NAMES`, 118 incl. fleet tools).
pub const BUILTIN_TOOL_NAMES: [&str; 118] = [
    "computer_observe",
    "computer_act",
    "browser_navigate",
    "browser_snapshot",
    "browser_act",
    "list_files",
    "read_file",
    "write_file",
    "attach_file",
    "shell",
    "user_computer_list",
    "user_computer_shell",
    "user_computer_observe",
    "user_computer_act",
    "open_path",
    "launch_app",
    "request_takeover",
    "ask_user",
    "connect_app",
    "message_user",
    "request_secret",
    "generate_secret",
    "list_secrets",
    "secret_request",
    "forget_secret",
    "render_plot",
    "show_products",
    "save_page",
    "generate_image",
    "generate_video",
    "add_mcp_server",
    "remove_mcp_server",
    "remember",
    "read_memory_archive",
    "delete_shared_memory",
    "suggest_team_learning",
    "web_search",
    "web_fetch",
    "service_call",
    "cloud_agent_launch",
    "cloud_agent_status",
    "cloud_agent_reply",
    "cloud_agent_cancel",
    "request_purchase",
    "purchase_status",
    "paid_request",
    "connect_credential_proxy",
    "search_history",
    "read_history",
    "read_meeting_transcript",
    "broadcast_team_chat_reply",
    "get_team_chat_message_link",
    "delete_team_chat_message",
    "list_calendars",
    "list_calendar_events",
    "create_calendar_event",
    "list_reminders",
    "create_reminder",
    "complete_reminder",
    "phone_app_usage",
    "read_usage",
    "read_email",
    "delete_email",
    "claim_email_address",
    "send_email",
    "save_memory",
    "recall_memory",
    "forget_memory",
    "reflect_memory",
    "task_catalog",
    "scratchpad_list",
    "scratchpad_add",
    "scratchpad_update",
    "scratchpad_complete",
    "scratchpad_remove",
    "board_tickets",
    "ticket_get",
    "ticket_create",
    "ticket_update",
    "ticket_comment",
    "collections",
    "save_collection",
    "workspace_calendar",
    "schedule_create",
    "schedule_list",
    "schedule_events",
    "schedule_update",
    "schedule_cancel",
    "routine_items",
    "end_call",
    "call_user",
    "place_call",
    "read_phone_call",
    "skill_read",
    "skill_create",
    "skill_update",
    "skill_delete",
    "run_subagent",
    "create_space",
    "spawn_bot",
    "update_bot",
    "list_fleet",
    "create_group",
    "update_group",
    "organize_bot",
    "set_child_instructions",
    "set_child_bot_model",
    "create_child_routine",
    "archive_bot",
    "message_bot",
    "handoff_to_bot",
    "post_to_group",
    "update_preferences",
    "suggest_approval_rule",
    "feedback",
    "connect_agent",
    "respond_agent_connection",
    "message_agent",
];

const RETIRED_SERVICE_SEARCH: &str = "service_search";

/// TS `isBuiltinToolName`.
pub fn is_builtin_tool_name(name: &str) -> bool {
    BUILTIN_TOOL_NAMES.contains(&name)
}

/// TS `disabledBuiltinToolSet`: trims, maps retired `service_search` to `service_call`.
pub fn disabled_builtin_tool_set(names: Option<&[String]>) -> HashSet<String> {
    let mut disabled = HashSet::new();
    let Some(names) = names else { return disabled };
    for raw in names {
        let name = raw.trim();
        if name == RETIRED_SERVICE_SEARCH {
            disabled.insert("service_call".to_string());
        } else if is_builtin_tool_name(name) {
            disabled.insert(name.to_string());
        }
    }
    disabled
}

/// TS `DisabledBuiltinToolsSchema` validation half (array of trimmed 1..64, max count,
/// each known or retired). The transform half is [`disabled_builtin_tool_set`].
pub fn validate_disabled_builtin_tools(names: &[String]) -> Result<(), ValidationError> {
    if names.len() > BUILTIN_TOOL_NAMES.len() + 1 {
        return Err(ValidationError::new("disabled_builtin_tools_too_many"));
    }
    for name in names {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 64 {
            return Err(ValidationError::new("disabled_builtin_tools_length"));
        }
        if trimmed != RETIRED_SERVICE_SEARCH && !is_builtin_tool_name(trimmed) {
            return Err(ValidationError::new("unknown_builtin_tool"));
        }
    }
    Ok(())
}

/// TS `DisabledBuiltinToolsSchema` full parse: validate, then transform to the deduped set.
pub fn parse_disabled_builtin_tools(names: &[String]) -> Result<Vec<String>, ValidationError> {
    validate_disabled_builtin_tools(names)?;
    let mut out: Vec<String> = Vec::new();
    for name in disabled_builtin_tool_set(Some(names)) {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_tool_names_and_disabled_set() {
        assert_eq!(BUILTIN_TOOL_NAMES.len(), 118);
        assert_eq!(FLEET_TOOL_NAMES.len(), 7);
        assert!(is_builtin_tool_name("shell"));
        assert!(!is_builtin_tool_name("service_search"));
        let set = disabled_builtin_tool_set(Some(&[
            " shell ".to_string(),
            "service_search".to_string(),
            "unknown_tool".to_string(),
        ]));
        assert!(set.contains("shell") && set.contains("service_call"));
        assert!(validate_disabled_builtin_tools(&["nope".to_string()]).is_err());
        assert!(validate_disabled_builtin_tools(&["shell".to_string()]).is_ok());
    }
}
