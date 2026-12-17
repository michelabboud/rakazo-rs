//! Saved-rule presentation and choices (TOOL-36 P12/P20/
//! P21): TS `approval-rule-settings.ts` plus the mode
//! mapping and card-block checks from `action-approval.ts`.
//! Rule resolution itself lives in `approval_policy`.

use std::collections::HashMap;

use rakazo_contracts::approval_rule_value::{
    approval_rule_target_key, parse_connection_tool_rule_value,
};
use rakazo_contracts::bots_builtin::BUILTIN_TOOL_NAMES;
use rakazo_contracts::integrations::{
    ActionApprovalEffect, ActionApprovalMatchKind, ActionApprovalRule, AppPermissionTool,
    ApprovalMode, ApprovalRuleRemoveInput, ApprovalRuleSetInput, ApprovalRuleSetMatchKind,
    EffectiveApprovalTarget,
};
use rakazo_contracts::ids::Id;

use crate::approvals::{connector_tool_requires_approval, tool_allows_standing_approval};

/// The order rule lists group by: what goes through, what
/// asks, what is refused.
pub const APPROVAL_RULE_EFFECTS: [ActionApprovalEffect; 3] = [
    ActionApprovalEffect::AlwaysAllow,
    ActionApprovalEffect::RequireApproval,
    ActionApprovalEffect::Deny,
];

/// Whether a rule with this effect does anything in this
/// mode: Never ask honours only blocks.
pub fn approval_rule_applies(mode: Option<ApprovalMode>, effect: ActionApprovalEffect) -> bool {
    mode != Some(ApprovalMode::Never) || effect == ActionApprovalEffect::Deny
}

/// The effects a person can switch a rule to. An older
/// category rule can only be removed, and a tool a person
/// approves every time cannot be allowed, though it can
/// still be blocked.
pub fn approval_rule_effect_choices(rule: &ActionApprovalRule) -> Vec<ActionApprovalEffect> {
    if rule.match_kind == ActionApprovalMatchKind::Category {
        return Vec::new();
    }
    if rule.match_kind == ActionApprovalMatchKind::Tool
        && !tool_allows_standing_approval(&rule.match_value)
    {
        return APPROVAL_RULE_EFFECTS
            .into_iter()
            .filter(|effect| *effect != ActionApprovalEffect::AlwaysAllow)
            .collect();
    }
    APPROVAL_RULE_EFFECTS.to_vec()
}

/// The mode a stored preference means. Skipping approvals
/// is Never ask, an enabled review is Auto.
pub fn approval_mode_from_preference(enabled: bool, skip_approvals: bool) -> ApprovalMode {
    if skip_approvals {
        ApprovalMode::Never
    } else if enabled {
        ApprovalMode::Auto
    } else {
        ApprovalMode::Ask
    }
}

pub fn approval_preference_from_mode(mode: ApprovalMode) -> (bool, bool) {
    (mode == ApprovalMode::Auto, mode == ApprovalMode::Never)
}

/// A permission a person can pick for one tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppToolPermission {
    Default,
    AlwaysAllow,
    RequireApproval,
    Deny,
}

impl AppToolPermission {
    pub fn from_effect(effect: ActionApprovalEffect) -> Self {
        match effect {
            ActionApprovalEffect::AlwaysAllow => AppToolPermission::AlwaysAllow,
            ActionApprovalEffect::RequireApproval => AppToolPermission::RequireApproval,
            ActionApprovalEffect::Deny => AppToolPermission::Deny,
        }
    }
}

pub fn app_tool_permission_choices(mode: Option<ApprovalMode>) -> Vec<(AppToolPermission, bool)> {
    let mut choices = vec![(AppToolPermission::Default, false)];
    for effect in APPROVAL_RULE_EFFECTS {
        choices.push((
            AppToolPermission::from_effect(effect),
            !approval_rule_applies(mode, effect),
        ));
    }
    choices
}

/// Split the permission list into reads (no approval needed
/// for the name) and everything that asks.
pub fn group_app_permission_tools(
    tools: &[AppPermissionTool],
) -> (Vec<&AppPermissionTool>, Vec<&AppPermissionTool>) {
    let (mut reads, mut other) = (Vec::new(), Vec::new());
    for tool in tools {
        let name = tool
            .approval_key
            .as_deref()
            .filter(|key| key.starts_with("mcp__"))
            .unwrap_or(&tool.name);
        if connector_tool_requires_approval(name, tool.read_only) {
            other.push(tool);
        } else {
            reads.push(tool);
        }
    }
    (reads, other)
}

/// Tool rules keyed by lower-cased match value.
pub type AppToolRules = HashMap<String, ActionApprovalRule>;

pub fn app_tool_rules(rules: &[ActionApprovalRule]) -> AppToolRules {
    rules
        .iter()
        .filter(|rule| rule.match_kind == ActionApprovalMatchKind::Tool)
        .map(|rule| (rule.match_value.to_lowercase(), rule.clone()))
        .collect()
}

/// The `approvalRules/set` or `approvalRules/remove` input
/// for one permission change; `None` for an unchanged default.
pub enum AppToolPermissionRequest {
    Set(ApprovalRuleSetInput),
    Remove(ApprovalRuleRemoveInput),
}

pub fn app_tool_permission_request(
    key: &str,
    permission: AppToolPermission,
    rules: &AppToolRules,
    expected_target: EffectiveApprovalTarget,
) -> Option<AppToolPermissionRequest> {
    if permission == AppToolPermission::Default {
        let rule = rules.get(&key.to_lowercase())?;
        return Some(AppToolPermissionRequest::Remove(ApprovalRuleRemoveInput {
            scope: None,
            expected_target: Some(expected_target),
            id: rule.id.clone(),
        }));
    }
    let effect = match permission {
        AppToolPermission::AlwaysAllow => ActionApprovalEffect::AlwaysAllow,
        AppToolPermission::RequireApproval => ActionApprovalEffect::RequireApproval,
        AppToolPermission::Deny => ActionApprovalEffect::Deny,
        AppToolPermission::Default => unreachable!(),
    };
    Some(AppToolPermissionRequest::Set(ApprovalRuleSetInput {
        scope: None,
        expected_target: Some(expected_target),
        effect,
        match_kind: ApprovalRuleSetMatchKind::Tool,
        match_value: key.to_owned(),
    }))
}

const APP_TOOL_RULE_PREFIX: &str = "app-tool/";

/// The rule value an app tool saves its approvals under.
#[derive(Clone, Debug, Default)]
pub struct AppToolRoute<'a> {
    pub connection_id: Option<&'a str>,
    pub connector_id: &'a str,
    pub resource_id: Option<&'a str>,
    pub tool_name: &'a str,
}

pub fn app_tool_approval_key(route: &AppToolRoute<'_>) -> Option<String> {
    if route.connection_id.is_none() || route.resource_id.is_none() {
        return None;
    }
    let parts = serde_json::json!([
        route.connector_id,
        route.resource_id.unwrap(),
        route.tool_name
    ]);
    Some(format!("{APP_TOOL_RULE_PREFIX}{parts}"))
}

/// The name approvals are saved under for one call, and the
/// names a saved rule may use instead.
pub fn connector_tool_approval_identity(
    name: &str,
    route: Option<&AppToolRoute<'_>>,
    previous_name: Option<&str>,
) -> (String, Vec<String>) {
    let approval_name = match route {
        Some(route) if route.connection_id.is_some() => route.tool_name.to_owned(),
        _ => name.to_owned(),
    };
    let mut aliases = Vec::new();
    if approval_name != name {
        aliases.push(name.to_owned());
    }
    if let Some(route) = route
        && let Some(key) = app_tool_approval_key(route)
    {
        aliases.push(key);
    }
    if let Some(previous) = previous_name {
        aliases.push(previous.to_owned());
    }
    (approval_name, aliases)
}

/// TS `humanizeToolName`: underscores become spaces, the
/// whole name lower-cases, then the first letter rises.
pub fn humanize_tool_name(name: &str) -> String {
    let spaced = name.replace('_', " ");
    let trimmed = spaced.trim();
    if trimmed.is_empty() {
        return name.to_owned();
    }
    let lower = trimmed.to_lowercase();
    let mut chars = lower.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => name.to_owned(),
    }
}

/// A connection action path as a person reads it: the
/// leading `tools` segment and camelCase humps become words.
pub fn connection_tool_action_label(path: &str) -> String {
    let mut text = path.to_owned();
    if let Some(rest) = text.strip_prefix("tools")
        && (rest.starts_with('.') || rest.starts_with('['))
    {
        text = rest.to_owned();
    }
    let mut spaced = String::with_capacity(text.len() + 4);
    let mut previous: Option<char> = None;
    for c in text.chars() {
        if c.is_ascii_uppercase()
            && previous.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit())
        {
            spaced.push(' ');
        }
        spaced.push(c);
        previous = Some(c);
    }
    let cleaned: String = spaced
        .chars()
        .map(|c| {
            if matches!(c, '.' | '[' | ']' | '"' | '\'' | '-') {
                ' '
            } else {
                c
            }
        })
        .collect();
    humanize_tool_name(&cleaned)
}

/// A site reads as itself; a tool, app or older category by
/// its name.
pub fn approval_rule_label(rule: &ActionApprovalRule) -> String {
    if rule.match_kind == ActionApprovalMatchKind::ConnectionTool
        && let Some(target) = parse_connection_tool_rule_value(&rule.match_value)
    {
        return format!(
            "{} · {}",
            connection_tool_action_label(&target.path),
            target.connection_name
        );
    }
    if rule.match_kind == ActionApprovalMatchKind::Site {
        return rule.match_value.clone();
    }
    if rule.match_kind == ActionApprovalMatchKind::Tool
        && let Some(rest) = rule.match_value.strip_prefix(APP_TOOL_RULE_PREFIX)
        && let Ok(serde_json::Value::Array(parts)) = serde_json::from_str::<serde_json::Value>(rest)
        && parts.len() >= 3
        && parts[1].is_string()
        && parts[2].is_string()
    {
        return format!(
            "{} · {}",
            humanize_tool_name(parts[1].as_str().unwrap()),
            humanize_tool_name(parts[2].as_str().unwrap())
        );
    }
    humanize_tool_name(&rule.match_value)
}

pub fn approval_rule_path(rule: &ActionApprovalRule) -> Option<String> {
    if rule.match_kind == ActionApprovalMatchKind::ConnectionTool {
        parse_connection_tool_rule_value(&rule.match_value).map(|target| target.path)
    } else {
        None
    }
}

/// The list with `saved` replacing any rule for the same
/// target (connection rules keep their path's case).
pub fn with_saved_approval_rule(
    current: &[ActionApprovalRule],
    saved: ActionApprovalRule,
) -> Vec<ActionApprovalRule> {
    let target = approval_rule_target_key(saved.match_kind, &saved.match_value);
    let mut next: Vec<ActionApprovalRule> = current
        .iter()
        .filter(|rule| {
            rule.match_kind != saved.match_kind
                || approval_rule_target_key(rule.match_kind, &rule.match_value) != target
        })
        .cloned()
        .collect();
    next.push(saved);
    next
}

/// A built-in tool a person can add a rule for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRuleChoice {
    pub label: String,
    pub match_value: String,
}

/// Every built-in tool with no rule yet, by label. Apps are
/// left out: an app rule matches a kind guessed from the
/// action's name, which some providers' actions lack.
pub fn approval_rule_choices(rules: &[ActionApprovalRule]) -> Vec<ApprovalRuleChoice> {
    let taken: std::collections::HashSet<String> = rules
        .iter()
        .filter(|rule| rule.match_kind == ActionApprovalMatchKind::Tool)
        .map(|rule| rule.match_value.to_lowercase())
        .collect();
    let mut choices: Vec<ApprovalRuleChoice> = BUILTIN_TOOL_NAMES
        .iter()
        .filter(|name| !taken.contains(**name))
        .map(|name| ApprovalRuleChoice {
            label: humanize_tool_name(name),
            match_value: (*name).to_owned(),
        })
        .collect();
    choices.sort_by(|left, right| left.label.cmp(&right.label));
    choices
}

/// The answers an approval card offers in the menu beside
/// its title rather than as buttons: a routine's Always
/// allow, and every site on a fetch. Only when the card
/// offers Always allow at all.
pub fn approval_menu_answers(
    action_ids: &[&str],
    routine_update: bool,
    any_site: bool,
) -> Vec<String> {
    if !action_ids.contains(&"always") {
        return Vec::new();
    }
    let mut answers = Vec::new();
    if routine_update {
        answers.push("always".to_owned());
    }
    if any_site {
        answers.push(rakazo_contracts::integrations::ALLOW_ANY_SITE_ANSWER.to_owned());
    }
    answers
}

/// Whether a block is an approval ask (allow + deny, and
/// only allow/always/deny beside them) with an effect to
/// decide.
pub fn is_approval_ask_block(kind: &str, effect_id: Option<&str>, action_ids: &[&str]) -> bool {
    if kind != "ask" || effect_id.is_none() || action_ids.is_empty() {
        return false;
    }
    let ids: std::collections::HashSet<&str> = action_ids.iter().copied().collect();
    ids.contains("allow")
        && ids.contains("deny")
        && ids.iter().all(|id| matches!(*id, "allow" | "always" | "deny"))
}

/// The id a rule carries, for remove inputs.
pub fn rule_id(rule: &ActionApprovalRule) -> Id {
    rule.id.clone()
}
