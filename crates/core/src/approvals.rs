//! TS source: ~/projects/rakazo/packages/core/src/runs/action-approval.ts
//!
//! Approval classifiers ported 1:1 from the TypeScript module: which tool
//! calls need approval (`tool_requires_approval`), which need a person every
//! time (`tool_requires_explicit_approval`), the connector read-only vs
//! mutating name rules (`connector_tool_requires_approval`), the outside-run
//! gate (`outside_run_tool_requires_approval`), result taint
//! (`tool_result_taints_run`), and the unattended-card expiry
//! (`unattended_approval_expire_after_ms`).
//!
//! The TS connector patterns are boundary-anchored regexes over `_`/`-`
//! separated words. They are matched here by splitting the lowercased tool
//! name into `_`/`-` segments and comparing whole segments, which is
//! equivalent for these patterns and needs no regex dependency.
//!
//! Not ported here: the saved-rule resolution (`resolve_action_approval*`,
//! `plan_action_gate`), the batch/site gates, and the review predicates.
//! Those need the contracts `ActionApprovalRule` type and sibling core
//! modules (`given-arguments`, `egress`, `show-products-links`) that are
//! ported separately; see the Wave 2 plan in docs/04-ember-execution-plan.md.

/// Default unattended approval expiry: 30 minutes.
/// TS: `UNATTENDED_APPROVAL_EXPIRE_AFTER_MS`.
pub const UNATTENDED_APPROVAL_EXPIRE_AFTER_MS: i64 = 30 * 60 * 1000;

/// Shortest accepted unattended expiry: one minute. TS:
/// `UNATTENDED_APPROVAL_MIN_MS`.
pub const UNATTENDED_APPROVAL_MIN_MS: i64 = 60 * 1000;

/// Longest accepted unattended expiry: thirty days. TS:
/// `UNATTENDED_APPROVAL_MAX_MS`.
pub const UNATTENDED_APPROVAL_MAX_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// Env var read for the unattended expiry override.
pub const UNATTENDED_APPROVAL_EXPIRE_ENV: &str = "UNATTENDED_APPROVAL_EXPIRE_AFTER_MS";

/// Built-ins that never ask for approval by default. TS:
/// `APPROVAL_EXEMPT_TOOLS`.
const APPROVAL_EXEMPT_TOOLS: &[&str] = &[
    "computer_observe",
    "computer_act",
    "browser_navigate",
    "browser_snapshot",
    "browser_act",
    "list_files",
    "user_computer_list",
    "read_file",
    "read_history",
    "read_memory_archive",
    "search_history",
    "write_file",
    "shell",
    "open_path",
    "launch_app",
    "remember",
    "suggest_team_learning",
    "request_takeover",
    "request_secret",
    "generate_secret",
    "run_subagent",
    "spawn_bot",
    "schedule_create",
    "schedule_list",
    "schedule_events",
    "schedule_update",
    "schedule_cancel",
    "list_fleet",
    "organize_bot",
    // The wallet owner approves every purchase in the wallet itself; a card
    // here would ask twice.
    "request_purchase",
];

/// Built-ins that only look, or only speak to the owner: free even when
/// outside text started the run. TS: `OUTSIDE_RUN_SAFE_BUILTIN_TOOLS`.
const OUTSIDE_RUN_SAFE_BUILTIN_TOOLS: &[&str] = &[
    "ask_user",
    "attach_file",
    "browser_snapshot",
    "cloud_agent_status",
    "computer_observe",
    "get_team_chat_message_link",
    "list_files",
    "user_computer_list",
    "list_fleet",
    "list_secrets",
    "message_user",
    "purchase_status",
    "read_email",
    "read_file",
    "read_history",
    "read_memory_archive",
    "recall_memory",
    "reflect_memory",
    "request_takeover",
    "run_subagent",
    "schedule_list",
    "schedule_events",
    "scratchpad_list",
    "search_history",
    "skill_read",
    "task_catalog",
    "web_fetch",
    "web_search",
];

/// Built-ins that always require approval (unless exempt above). TS:
/// `APPROVAL_REQUIRED_BUILTIN_TOOLS`.
const APPROVAL_REQUIRED_BUILTIN_TOOLS: &[&str] = &[
    "create_calendar_event",
    "create_reminder",
    "complete_reminder",
    "generate_image",
    "generate_video",
    "service_call",
    "archive_bot",
    "secret_request",
    "forget_secret",
    "forget_memory",
    "delete_shared_memory",
    "skill_delete",
    "remove_mcp_server",
    // Permanent, and only for mail the bot received; its owner may still want it.
    "delete_email",
    "cloud_agent_launch",
    "cloud_agent_reply",
    "cloud_agent_cancel",
    "user_computer_shell",
    "user_computer_observe",
    "user_computer_act",
    "feedback",
    "send_email",
    "create_space",
    "set_child_bot_model",
];

/// Security-boundary changes: a person must approve, every time; no
/// standing rule or auto-review passes them. TS:
/// `EXPLICIT_APPROVAL_BUILTIN_TOOLS`.
const EXPLICIT_APPROVAL_BUILTIN_TOOLS: &[&str] = &[
    // Permanent: the owner sees the exact address before it is theirs for good.
    "claim_email_address",
    // Calls a stranger in the user's name: the owner sees who, why and what
    // it may say, every time.
    "place_call",
    "respond_agent_connection",
    "set_child_instructions",
    "suggest_approval_rule",
];

/// Read-only connector words. TS: `READ_ONLY_CONNECTOR_PATTERN`
/// `(^|[_-])(get|list|search|find|read)([_-]|$)`.
const READ_ONLY_CONNECTOR_WORDS: &[&str] = &["get", "list", "search", "find", "read"];

/// Mutating connector words. TS: `MUTATING_CONNECTOR_PATTERN`
/// `(^|[_-])(accept|add|approve|archive|assign|buy|cancel|charge|checkout|close|commit|copy|create|delete|deploy|disable|enable|execute|forward|grant|invite|link|mark|merge|modify|move|patch|pay|post|publish|purchase|put|register|reject|remove|rename|replace|reply|reset|revoke|run|schedule|send|set|share|start|stop|submit|subscribe|trigger|unassign|unlink|unsubscribe|update|upload|upsert|write)([_-]|$)`.
const MUTATING_CONNECTOR_WORDS: &[&str] = &[
    "accept",
    "add",
    "approve",
    "archive",
    "assign",
    "buy",
    "cancel",
    "charge",
    "checkout",
    "close",
    "commit",
    "copy",
    "create",
    "delete",
    "deploy",
    "disable",
    "enable",
    "execute",
    "forward",
    "grant",
    "invite",
    "link",
    "mark",
    "merge",
    "modify",
    "move",
    "patch",
    "pay",
    "post",
    "publish",
    "purchase",
    "put",
    "register",
    "reject",
    "remove",
    "rename",
    "replace",
    "reply",
    "reset",
    "revoke",
    "run",
    "schedule",
    "send",
    "set",
    "share",
    "start",
    "stop",
    "submit",
    "subscribe",
    "trigger",
    "unassign",
    "unlink",
    "unsubscribe",
    "update",
    "upload",
    "upsert",
    "write",
];

/// Compound connector joins. TS: `COMPOUND_CONNECTOR_ACTION_PATTERN`
/// `[_-](and|or|then)[_-]` (a separator is required on both sides).
const COMPOUND_CONNECTOR_WORDS: &[&str] = &["and", "or", "then"];

/// Tools whose results bring in nothing from outside during the run:
/// confirmations of the bot's own writes, the owner's answers, and the
/// product's own saved state. Every other result taints the run; new tools
/// taint by default. TS: `OWN_STATE_RESULT_TOOLS`.
const OWN_STATE_RESULT_TOOLS: &[&str] = &[
    "ask_user",
    // Only confirms what the bot itself sent.
    "send_email",
    "connect_app",
    // Only confirms the bot's own address.
    "claim_email_address",
    "delete_email",
    "end_call",
    "feedback",
    "generate_secret",
    // Only confirms the call was placed; what the other side said comes from
    // read_phone_call.
    "place_call",
    "list_fleet",
    "list_secrets",
    "message_user",
    "read_history",
    "recall_memory",
    "reflect_memory",
    "remember",
    "render_plot",
    "show_products",
    "request_secret",
    "save_memory",
    "save_page",
    "delete_shared_memory",
    "suggest_team_learning",
    "schedule_cancel",
    "schedule_create",
    "schedule_list",
    "schedule_update",
    "scratchpad_add",
    "scratchpad_complete",
    "scratchpad_list",
    "scratchpad_remove",
    "scratchpad_update",
    "search_history",
    "skill_create",
    "skill_delete",
    "skill_read",
    "skill_update",
    "task_catalog",
    "update_preferences",
    "write_file",
];

/// Triggers whose approval cards expire unanswered. TS:
/// `UNATTENDED_TRIGGERS`.
const UNATTENDED_TRIGGERS: &[&str] = &["routine", "webhook", "bot_message", "spawn", "tickets"];

/// Lowercase `_`/`-` separated segments of a tool name.
fn connector_segments(tool_name: &str) -> Vec<String> {
    tool_name
        .to_lowercase()
        .split(['_', '-'])
        .map(str::to_owned)
        .collect()
}

/// Whether any whole segment equals one of `words`. Matches the TS
/// `(^|[_-])(word)([_-]|$)` boundary patterns.
fn has_connector_segment(segments: &[String], words: &[&str]) -> bool {
    segments
        .iter()
        .any(|segment| words.contains(&segment.as_str()))
}

/// Whether an interior segment is `and`/`or`/`then`, matching TS
/// `[_-](and|or|then)[_-]`: the join needs a separator on both sides, so a
/// leading or trailing join word does not count.
fn has_compound_join(segments: &[String]) -> bool {
    if segments.len() < 3 {
        return false;
    }
    segments[1..segments.len() - 1]
        .iter()
        .any(|segment| COMPOUND_CONNECTOR_WORDS.contains(&segment.as_str()))
}

/// Whether `tool_name` names a connector (the segment before the first
/// `_`/`-` join), or the longest known `connector_kinds` slug that prefixes
/// it. TS: `connectorKindFromToolName`, including the plain-slug rule
/// `^[a-z0-9]+(_[a-z0-9]+)?$` for the part before the first hyphen.
pub fn connector_kind_from_tool_name(tool_name: &str, connector_kinds: &[&str]) -> String {
    let normalized = tool_name.to_lowercase();
    let mut matched: Option<String> = None;
    for kind in connector_kinds {
        let kind = kind.to_lowercase();
        if (normalized == kind
            || normalized.starts_with(&format!("{kind}_"))
            || normalized.starts_with(&format!("{kind}-")))
            && matched
                .as_ref()
                .is_none_or(|current| kind.len() > current.len())
        {
            matched = Some(kind);
        }
    }
    if let Some(matched) = matched {
        return matched;
    }
    if let Some(hyphen) = normalized.find('-')
        && hyphen > 0
    {
        let slug = &normalized[..hyphen];
        if is_plain_connector_slug(slug) {
            return slug.to_owned();
        }
    }
    normalized
        .split('_')
        .next()
        .unwrap_or(&normalized)
        .to_owned()
}

/// `^[a-z0-9]+(_[a-z0-9]+)?$` on an already-lowercased slug.
fn is_plain_connector_slug(slug: &str) -> bool {
    let mut parts = slug.split('_');
    let head = parts.next().unwrap_or_default();
    if head.is_empty()
        || !head
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return false;
    }
    match parts.next() {
        None => true,
        Some(tail) => {
            !tail.is_empty()
                && parts.next().is_none()
                && tail
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        }
    }
}

/// Whether a connector tool needs approval. `read_only` is the connector
/// tool's declared effect (`Some(false)` is a declared write). A declared
/// write always needs approval. A declared read never relaxes the name
/// check: the provider chooses both the name and the hint. TS:
/// `connectorToolRequiresApproval`.
pub fn connector_tool_requires_approval(tool_name: &str, read_only: Option<bool>) -> bool {
    if read_only == Some(false) {
        return true;
    }
    let segments = connector_segments(tool_name);
    if has_connector_segment(&segments, MUTATING_CONNECTOR_WORDS) {
        return true;
    }
    if has_compound_join(&segments) {
        return true;
    }
    !has_connector_segment(&segments, READ_ONLY_CONNECTOR_WORDS)
}

/// Security-boundary changes cannot be auto-reviewed or permanently allowed.
/// TS: `toolRequiresExplicitApproval`.
pub fn tool_requires_explicit_approval(tool_name: &str) -> bool {
    EXPLICIT_APPROVAL_BUILTIN_TOOLS.contains(&tool_name)
}

/// Whether a continuation tool may be covered by a standing approval rule.
/// Standing rules store only names, including legacy names from approval
/// cards; MCP continuation names (`resume`,
/// `installed.resume[.N]`, `[installed.]installed__<id>__resume[.N]`,
/// `[mcp.]mcp__<id>__resume[.N]`) never allow one. TS:
/// `toolAllowsStandingApproval` with `MCP_CONTINUATION_RULE_NAME`.
pub fn tool_allows_standing_approval(tool_name: &str) -> bool {
    let name = tool_name.trim().to_lowercase();
    !tool_requires_explicit_approval(&name) && !is_mcp_continuation_rule_name(&name)
}

/// Manual matcher for the TS `MCP_CONTINUATION_RULE_NAME` pattern on an
/// already trimmed, lowercased name.
fn is_mcp_continuation_rule_name(name: &str) -> bool {
    if name == "resume" {
        return true;
    }
    // The installed/mcp alternatives allow one trailing ".<digits>" suffix;
    // the bare `resume` alternative does not.
    let base = match name.rfind('.') {
        Some(dot)
            if name[dot + 1..].bytes().all(|b| b.is_ascii_digit())
                && !name[dot + 1..].is_empty() =>
        {
            &name[..dot]
        }
        _ => name,
    };
    if base == "installed.resume" {
        return true;
    }
    mcp_resume_tail(base, "installed__", &["installed."])
        || mcp_resume_tail(base, "mcp__", &["mcp."])
        || mcp_resume_tail(base, "installed__", &[])
}

/// Whether `base` is `[prefix]head<id>__resume` with a non-empty,
/// dot-free id. TS: `(?:installed\.)?installed__[^.]+__resume` and
/// `(?:mcp\.)?mcp__[^.]+__resume`.
fn mcp_resume_tail(base: &str, head: &str, prefixes: &[&str]) -> bool {
    for prefix in prefixes.iter().chain(std::iter::once(&"")) {
        let Some(rest) = base.strip_prefix(prefix) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix(head) else {
            continue;
        };
        let Some(id) = rest.strip_suffix("__resume") else {
            continue;
        };
        if !id.is_empty() && !id.contains('.') {
            return true;
        }
    }
    false
}

/// Whether a built-in tool call needs approval by default: exempt tools
/// never ask, explicit-approval and required built-ins always do, and
/// connector tools follow `connector_tool_requires_approval`. TS:
/// `toolRequiresApproval`.
pub fn tool_requires_approval(
    tool_name: &str,
    via_connector: bool,
    read_only: Option<bool>,
) -> bool {
    if APPROVAL_EXEMPT_TOOLS.contains(&tool_name) {
        return false;
    }
    if tool_requires_explicit_approval(tool_name) {
        return true;
    }
    if APPROVAL_REQUIRED_BUILTIN_TOOLS.contains(&tool_name) {
        return true;
    }
    if via_connector {
        return connector_tool_requires_approval(tool_name, read_only);
    }
    false
}

/// A run a webhook started carries text someone else may have written, so a
/// built-in outside `OUTSIDE_RUN_SAFE_BUILTIN_TOOLS` is gated there even if
/// the owner's own runs never ask for it. TS:
/// `outsideRunToolRequiresApproval`.
pub fn outside_run_tool_requires_approval(trigger: &str, tool_name: &str) -> bool {
    trigger == "webhook" && !OUTSIDE_RUN_SAFE_BUILTIN_TOOLS.contains(&tool_name)
}

/// Whether this tool's result brings outside content into the run. TS:
/// `toolResultTaintsRun` (the inverse of `OWN_STATE_RESULT_TOOLS`).
pub fn tool_result_taints_run(tool_name: &str) -> bool {
    !OWN_STATE_RESULT_TOOLS.contains(&tool_name)
}

/// A connector read still sends its arguments to the connector's server.
/// Until outside content enters the run, those arguments come from the
/// owner's request. After that, a read skips approval only on a connector
/// this run already used before then or was approved for. TS:
/// `connectorReadRequiresApproval`.
pub fn connector_read_requires_approval(tainted: bool, connector_trusted: bool) -> bool {
    tainted && !connector_trusted
}

/// A run the owner started: their own message in the app or a chat app they
/// linked, a follow-up they wrote, the close of their call, or a routine,
/// whose prompt they wrote. A chat-app message from anyone else
/// (`other_person_chat`), bot messages, spawns, tickets and webhooks are
/// not, nor is anything new. TS: `isOwnerStartedRun`.
pub fn is_owner_started_run(
    trigger: &str,
    follow_up_from_user: bool,
    other_person_chat: bool,
) -> bool {
    if trigger == "follow_up" {
        return follow_up_from_user;
    }
    if trigger == "messaging" {
        return !other_person_chat;
    }
    trigger == "user" || trigger == "call_end" || trigger == "routine"
}

/// Runs nobody is watching when they ask: a schedule, a webhook, another
/// bot, or a ticket started them. An approval card one of them posts
/// expires unanswered after the unattended span; a card from a chat someone
/// is in stays open until answered. TS: `approvalCardExpires`.
pub fn approval_card_expires(trigger: &str) -> bool {
    UNATTENDED_TRIGGERS.contains(&trigger)
}

/// How long an unattended approval card stays open, in milliseconds: the
/// deployment's `UNATTENDED_APPROVAL_EXPIRE_AFTER_MS` when it names a span
/// from one minute to thirty days (inclusive), else the 30-minute default.
/// A blank, unreadable, or out-of-range value keeps the default; a value
/// with surrounding whitespace is trimmed, as JS `Number` does. TS:
/// `unattendedApprovalExpireAfterMs`.
pub fn unattended_approval_expire_after_ms(raw: Option<&str>) -> i64 {
    let Some(raw) = raw else {
        return UNATTENDED_APPROVAL_EXPIRE_AFTER_MS;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return UNATTENDED_APPROVAL_EXPIRE_AFTER_MS;
    }
    match trimmed.parse::<f64>() {
        Ok(value)
            if value.is_finite()
                && value >= UNATTENDED_APPROVAL_MIN_MS as f64
                && value <= UNATTENDED_APPROVAL_MAX_MS as f64 =>
        {
            value as i64
        }
        _ => UNATTENDED_APPROVAL_EXPIRE_AFTER_MS,
    }
}

/// `unattended_approval_expire_after_ms` reading
/// `UNATTENDED_APPROVAL_EXPIRE_AFTER_MS` from the process environment, as
/// the TS default parameter does. A missing or non-UTF-8 value keeps the
/// default.
pub fn unattended_approval_expire_after_ms_from_env() -> i64 {
    unattended_approval_expire_after_ms(
        std::env::var(UNATTENDED_APPROVAL_EXPIRE_ENV)
            .ok()
            .as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // TS test intent: action-approval.test.ts, `toolRequiresApproval`.

    #[test]
    fn requires_approval_for_consequential_builtins_and_connector_writes() {
        assert!(tool_requires_approval("destination.write", true, None));
        for name in [
            "secret_request",
            "forget_secret",
            "forget_memory",
            "delete_shared_memory",
            "skill_delete",
            "remove_mcp_server",
            "archive_bot",
            "cloud_agent_launch",
            "create_space",
        ] {
            assert!(tool_requires_approval(name, false, None), "{name}");
            assert!(!tool_requires_explicit_approval(name), "{name}");
        }
        assert!(!tool_requires_approval("list_secrets", false, None));
        // A random value the bot cannot read exposes nothing, and never
        // replaces a saved credential.
        assert!(!tool_requires_approval("generate_secret", false, None));
        assert!(!tool_requires_approval("delete_bot", false, None));
        assert!(tool_requires_approval("delete_bot", true, Some(true)));
        assert!(tool_requires_approval("delete_bot", true, Some(false)));
        // The wallet owner approves every purchase on the provider's side.
        assert!(!tool_requires_approval("request_purchase", false, None));
        assert!(!tool_requires_approval("purchase_status", false, None));
    }

    #[test]
    fn does_not_gate_read_only_or_local_work() {
        for name in [
            "list_files",
            "computer_observe",
            "read_file",
            "write_file",
            "shell",
            "remember",
            "spawn_bot",
            "run_subagent",
        ] {
            assert!(!tool_requires_approval(name, false, None), "{name}");
        }
    }

    #[test]
    fn explicit_approval_tools_always_ask_a_person() {
        assert!(tool_requires_approval(
            "set_child_instructions",
            false,
            None
        ));
        assert!(tool_requires_explicit_approval("set_child_instructions"));
        assert!(tool_requires_explicit_approval("respond_agent_connection"));
        assert!(tool_requires_approval(
            "respond_agent_connection",
            false,
            None
        ));
        for name in ["claim_email_address", "place_call", "suggest_approval_rule"] {
            assert!(tool_requires_explicit_approval(name), "{name}");
            assert!(tool_requires_approval(name, false, None), "{name}");
        }
    }

    #[test]
    fn child_bot_model_is_an_ordinary_approval() {
        assert!(tool_requires_approval("set_child_bot_model", false, None));
        assert!(!tool_requires_explicit_approval("set_child_bot_model"));
    }

    #[test]
    fn grouping_scheduling_and_reading_bots_do_not_ask() {
        for name in [
            "create_group",
            "update_group",
            "create_child_routine",
            "spawn_bot",
        ] {
            assert!(!tool_requires_approval(name, false, None), "{name}");
            assert!(!tool_requires_explicit_approval(name), "{name}");
        }
        for name in ["list_fleet", "organize_bot", "update_bot"] {
            assert!(!tool_requires_approval(name, false, None), "{name}");
            assert!(!tool_requires_explicit_approval(name), "{name}");
        }
        // Exemption wins even via a connector.
        assert!(!tool_requires_approval("organize_bot", true, None));
    }

    #[test]
    fn gates_connector_executes_except_obvious_reads() {
        assert!(tool_requires_approval("gmail_send_email", true, None));
        assert!(tool_requires_approval("crm_create_note", true, None));
        for name in [
            "get_contact",
            "contacts_get",
            "GMAIL_LIST_THREADS",
            "list_messages",
            "search_threads",
            "find_user",
            "read_inbox",
        ] {
            assert!(!tool_requires_approval(name, true, None), "{name}");
        }
        for name in [
            "contacts_get_or_create",
            "notion_search_and_update",
            "crm_get_then_upsert",
            "github_get_and_lock_issue",
        ] {
            assert!(tool_requires_approval(name, true, None), "{name}");
        }
    }

    #[test]
    fn schedule_update_classifies_like_schedule_create() {
        for name in ["schedule_create", "schedule_update"] {
            assert!(!tool_requires_approval(name, false, None), "{name}");
            assert!(!tool_requires_explicit_approval(name), "{name}");
            assert!(!tool_result_taints_run(name), "{name}");
        }
    }

    #[test]
    fn declared_write_with_read_looking_name_is_a_write() {
        for name in ["read_profile_card", "find_validator_record", "get_status"] {
            assert!(tool_requires_approval(name, true, Some(false)), "{name}");
        }
    }

    // TS test intent: action-approval.test.ts, `connectorToolRequiresApproval`.

    #[test]
    fn connector_matches_read_only_names() {
        assert!(!connector_tool_requires_approval("list_items", None));
        assert!(connector_tool_requires_approval("send_message", None));
    }

    #[test]
    fn connector_reads_hyphen_separated_words() {
        assert!(!connector_tool_requires_approval(
            "gmail-find-email",
            Some(true)
        ));
        assert!(!connector_tool_requires_approval(
            "google_calendar-list-events",
            Some(true)
        ));
        assert!(connector_tool_requires_approval(
            "gmail-send-email",
            Some(true)
        ));
        assert!(connector_tool_requires_approval(
            "google_sheets-get-or-create-row",
            Some(true)
        ));
        assert!(connector_tool_requires_approval(
            "hubspot-find-and-update-contact",
            Some(true)
        ));
    }

    #[test]
    fn connector_declared_write_always_asks() {
        assert!(connector_tool_requires_approval(
            "read_profile_card",
            Some(false)
        ));
        assert!(connector_tool_requires_approval(
            "find_validator_record",
            Some(false)
        ));
        assert!(!connector_tool_requires_approval(
            "read_profile_card",
            Some(true)
        ));
        assert!(!connector_tool_requires_approval("read_profile_card", None));
    }

    #[test]
    fn connector_declared_read_never_relaxes_mutating_or_ambiguous_names() {
        assert!(connector_tool_requires_approval("delete_item", Some(true)));
        assert!(connector_tool_requires_approval(
            "get_or_create_contact",
            Some(true)
        ));
        assert!(connector_tool_requires_approval("profile_card", Some(true)));
        // `load` is not a read-only word, declared or not.
        assert!(connector_tool_requires_approval(
            "warehouse-load-rows",
            Some(true)
        ));
    }

    #[test]
    fn connector_words_must_be_whole_segments() {
        // `get` inside `target`/`getaway` is not a segment; `lock` is not a
        // mutating word on its own (`github_get_and_lock_issue` asks via the
        // compound join, covered above).
        assert!(connector_tool_requires_approval("target_practice", None));
        assert!(connector_tool_requires_approval("getaway_car", None));
        assert!(!connector_tool_requires_approval("target_get", None));
    }

    // TS test intent: action-approval.test.ts, `connectorKindFromToolName`.

    #[test]
    fn connector_kind_from_tool_name_cases() {
        assert_eq!(
            connector_kind_from_tool_name("gmail_send_email", &[]),
            "gmail"
        );
        assert_eq!(
            connector_kind_from_tool_name(
                "microsoft_outlook_send_email",
                &["microsoft", "microsoft_outlook"]
            ),
            "microsoft_outlook"
        );
        let kinds = ["gmail", "google_calendar", "github"];
        assert_eq!(
            connector_kind_from_tool_name("gmail-find-email", &kinds),
            "gmail"
        );
        assert_eq!(
            connector_kind_from_tool_name("gmail-delete-email", &kinds),
            "gmail"
        );
        assert_eq!(
            connector_kind_from_tool_name("gmail-bulk-archive-emails", &kinds),
            "gmail"
        );
        assert_eq!(
            connector_kind_from_tool_name("google_calendar-list-events", &kinds),
            "google_calendar"
        );
        assert_eq!(
            connector_kind_from_tool_name("google_calendar-delete-event", &kinds),
            "google_calendar"
        );
        assert_eq!(
            connector_kind_from_tool_name("gmail_send_email", &kinds),
            "gmail"
        );
        assert_eq!(
            connector_kind_from_tool_name("gmail-find-email", &[]),
            "gmail"
        );
        assert_eq!(
            connector_kind_from_tool_name("google_calendar-list-events", &[]),
            "google_calendar"
        );
        assert_eq!(
            connector_kind_from_tool_name("COMPOSIO_MULTI_EXECUTE_TOOL", &[]),
            "composio"
        );
        assert_eq!(
            connector_kind_from_tool_name("mcp__server__tool", &[]),
            "mcp"
        );
        assert_eq!(
            connector_kind_from_tool_name("mcp__server-tool", &[]),
            "mcp"
        );
    }

    #[test]
    fn standing_approval_excludes_explicit_and_continuation_names() {
        assert!(tool_allows_standing_approval("shell"));
        assert!(!tool_allows_standing_approval("set_child_instructions"));
        for name in [
            "resume",
            "mcp__demo__resume",
            "installed__install-1__resume",
            "installed.resume.2",
            "installed.resume",
        ] {
            assert!(!tool_allows_standing_approval(name), "{name}");
        }
        // A bare `resume` with a digit suffix is not a continuation name,
        // and `mcp.` only prefixes the `mcp__` form.
        assert!(tool_allows_standing_approval("resume.2"));
        assert!(tool_allows_standing_approval("mcp.demo__resume"));
    }

    // TS test intent: action-approval.test.ts, outside-run gate, taint,
    // owner-started runs, card expiry, connector reads, unattended expiry.

    #[test]
    fn outside_run_gates_changing_builtins_only_on_webhook() {
        for name in [
            "shell",
            "write_file",
            "computer_act",
            "remember",
            "render_plot",
            "show_products",
            "add_mcp_server",
        ] {
            assert!(
                outside_run_tool_requires_approval("webhook", name),
                "{name}"
            );
            assert!(!outside_run_tool_requires_approval("user", name), "{name}");
        }
        for name in ["read_file", "computer_observe", "message_user", "ask_user"] {
            assert!(
                !outside_run_tool_requires_approval("webhook", name),
                "{name}"
            );
        }
    }

    #[test]
    fn outside_results_taint_including_connectors_and_new_tools() {
        for tool in [
            "web_fetch",
            "schedule_events",
            "web_search",
            "browser_snapshot",
            "computer_observe",
            "shell",
            "read_file",
            // Returns the text of the file it attached.
            "attach_file",
            "run_subagent",
            "gmail_list_messages",
            "some_future_tool",
        ] {
            assert!(tool_result_taints_run(tool), "{tool}");
        }
    }

    #[test]
    fn own_writes_and_saved_state_do_not_taint() {
        // A skill write confirms the bot's own arguments, so a second save
        // in a clean run stays clean.
        for tool in [
            "ask_user",
            "remember",
            "recall_memory",
            "skill_create",
            "skill_read",
            "skill_update",
            "skill_delete",
            "write_file",
            "show_products",
        ] {
            assert!(!tool_result_taints_run(tool), "{tool}");
        }
    }

    #[test]
    fn owner_started_run_cases() {
        for (trigger, from_user, expected) in [
            ("user", false, true),
            ("call_end", false, true),
            ("follow_up", true, true),
            ("follow_up", false, false),
            ("routine", false, true),
            ("messaging", false, true),
            ("bot_message", true, false),
            ("spawn", true, false),
            ("tickets", true, false),
            ("webhook", true, false),
            ("resume", true, false),
            ("unknown", true, false),
        ] {
            assert_eq!(
                is_owner_started_run(trigger, from_user, false),
                expected,
                "{trigger}"
            );
        }
        // A chat-app message from someone else is not owner-started.
        assert!(!is_owner_started_run("messaging", false, true));
    }

    #[test]
    fn approval_card_expires_only_when_unattended() {
        for trigger in ["routine", "webhook", "bot_message", "spawn", "tickets"] {
            assert!(approval_card_expires(trigger), "{trigger}");
        }
        for trigger in ["user", "messaging", "follow_up"] {
            assert!(!approval_card_expires(trigger), "{trigger}");
        }
    }

    #[test]
    fn connector_read_asks_only_when_tainted_and_untrusted() {
        assert!(!connector_read_requires_approval(false, false));
        assert!(!connector_read_requires_approval(true, true));
        assert!(connector_read_requires_approval(true, false));
    }

    #[test]
    fn unattended_expiry_uses_deployment_span_when_usable() {
        assert_eq!(
            unattended_approval_expire_after_ms(Some("7200000")),
            7_200_000
        );
        assert_eq!(unattended_approval_expire_after_ms(Some(" 60000 ")), 60_000);
        assert_eq!(
            unattended_approval_expire_after_ms(Some("2592000000")),
            2_592_000_000
        );
        assert_eq!(UNATTENDED_APPROVAL_EXPIRE_AFTER_MS, 30 * 60 * 1000);
    }

    #[test]
    fn unattended_expiry_keeps_default_for_unusable_values() {
        for raw in [
            None,
            Some(""),
            Some("   "),
            Some("soon"),
            Some("0"),
            Some("-1000"),
            Some("59999"),
            Some("2592000001"),
        ] {
            assert_eq!(
                unattended_approval_expire_after_ms(raw),
                30 * 60 * 1000,
                "{raw:?}"
            );
        }
    }
}
