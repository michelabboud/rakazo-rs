//! Wave 9 batch 2 — `approvalRules.*`, `autoReview.*` and the routines
//! watch-trigger contract rows still missing from `rpc_rrsm`.
//! Procedures: `approvalRules/{list,effective,set,remove}`,
//! `autoReview/{get,set}`, `routines/{mcpEventServers,mcpEventTypes}`.
//! The six client-called `routines.*` rows in
//! `docs/wave7-contract-gaps.md` are already implemented by `rpc_rrsm`
//! (seeded in-memory store), so this module does not re-register them;
//! it adds the two contract procedures `rpc_rrsm` never dispatched plus
//! the watch-config validation (`validate_routine_watch`) that mirrors
//! the TS `RoutineWatchSchema` refinements for the integrator to apply
//! on the create/update path.
//! TS sources: apps/api/src/routes/account.ts (`approvalRules.*`,
//! `autoReview.*` handlers + `loadAutoReviewSettings`), routes/
//! routines.ts (`mcpEventServers`/`mcpEventTypes`, `validateWatch`),
//! packages/db/src/bots/approval-settings.ts (`listApprovalRules`,
//! `saveApprovalRule`, `removeApprovalRule`,
//! `readEffectiveApprovalRules`, `findAutoReviewPreference`,
//! `saveAutoReviewPreference`, `ApprovalRulesChangedError`),
//! packages/db/src/spaces/space-settings.ts (`settingsTarget`),
//! packages/core/src/runs/action-approval.ts (matchers,
//! `resolveActionApprovalDetail` precedence, mode mapping,
//! `toolAllowsStandingApproval`), packages/core/src/runs/approval/
//! approval-rule-settings.ts (`approvalRuleTargetKey`), contracts
//! integrations/approvals.ts + routines/routine-watch.ts.
//!
//! Store: module-scoped in-memory [`Routines2Store`] with the account
//! and Space copies of a member's confirmations kept apart (TODO
//! (wave-8+): swap for the Postgres twins + actor resolution; the
//! fixture actor is `user_fixture` in `space_fixture`, as in rpc_rrsm).
//! Offline seams: `checkerAvailable` is false (no env checker or user
//! credential is seeded here); MCP event servers/types are the seeded
//! fixture connections, not a live `mcpEvents` port.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_contracts::{
    ids::Id,
    integrations::{
        ActionApprovalEffect, ActionApprovalMatchKind, ActionApprovalRule, ApprovalEffectiveOutput,
        ApprovalMode, ApprovalRuleRemoveInput, ApprovalRuleSetInput, ApprovalRuleSetMatchKind,
        AutoReviewSetInput, EffectiveApprovalTarget, ScopedBatchAction,
    },
    routines::{
        McpEventServerOutput, McpEventTypesInput, McpRoutineEventType, RoutineWatch,
        RoutineWatchKind, is_routine_watch_https_url,
    },
    spaces::SettingsScope,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::rpc::{ClientErrorKind, RpcError, client_error_status};

const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";
const FIXTURE_SPACE: &str = "space_fixture";
const APPROVAL_RULES_CHANGED: &str = "APPROVAL_RULES_CHANGED";
const CONNECTION_TOOL_PREFIX: &str = "connection-tool:";
const ANY_SITE_RULE_VALUE: &str = "*";
/// TS `defaultAutoReviewPreference` (routes/account.ts).
const DEFAULT_ENABLED: bool = true;
const DEFAULT_SKIP_APPROVALS: bool = false;
/// TS `MAX_MCP_ARGUMENT_BYTES` (routine-watch.ts).
const MAX_MCP_ARGUMENT_BYTES: usize = 16 * 1024;
const MAX_MCP_ARGUMENT_DEPTH: usize = 32;

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).expect("seed id is non-empty without NUL")
}

fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contracts types serialize")
}

fn rules_changed() -> RpcError {
    // TS `ApprovalRulesChangedError` also carries the
    // APPROVAL_RULES_CHANGED data payload; `rpc::RpcError` has no data
    // field yet (wave7 F4), so code/message/status match here.
    let _ = APPROVAL_RULES_CHANGED;
    RpcError {
        code: "CONFLICT",
        message: "Approval rules changed. Try again.".to_owned(),
        status: client_error_status(ClientErrorKind::Conflict),
    }
}

// ---------------------------------------------------------------------
// Core approval classifiers (packages/core/src/runs/action-approval.ts)
// ---------------------------------------------------------------------

/// TS `EXPLICIT_APPROVAL_BUILTIN_TOOLS`: permanent below, never a
/// standing always-allow.
const EXPLICIT_APPROVAL_TOOLS: [&str; 5] = [
    "claim_email_address",
    "place_call",
    "respond_agent_connection",
    "set_child_instructions",
    "suggest_approval_rule",
];
const EMAIL_CONNECTOR_SLUGS: [&str; 3] = ["gmail", "outlook", "microsoft_outlook"];
const PURCHASE_CONNECTOR_SLUGS: [&str; 4] = ["stripe", "shopify", "paypal", "square"];
const COMPOSIO_CODE_TOOLS: [&str; 2] = ["composio_remote_workbench", "composio_remote_bash_tool"];
const READ_ONLY_TOKENS: [&str; 5] = ["get", "list", "search", "find", "read"];
const MUTATING_TOKENS: [&str; 40] = [
    "accept", "add", "approve", "archive", "assign", "buy", "cancel", "charge", "checkout",
    "close", "commit", "copy", "create", "delete", "deploy", "disable", "enable", "execute",
    "forward", "grant", "invite", "link", "mark", "merge", "modify", "move", "patch", "pay",
    "post", "publish", "purchase", "put", "register", "reject", "remove", "rename", "replace",
    "reply", "reset", "revoke",
];
const MUTATING_TOKENS_2: [&str; 14] = [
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
];
const MUTATING_TOKENS_3: [&str; 3] = ["upload", "upsert", "write"];

/// Whether a tool name can never be always-allowed by a standing rule.
pub fn tool_requires_explicit_approval(tool_name: &str) -> bool {
    EXPLICIT_APPROVAL_TOOLS.contains(&tool_name.trim().to_lowercase().as_str())
}

/// TS `MCP_CONTINUATION_RULE_NAME`: resume-style MCP continuation tools
/// also refuse a standing allow.
fn is_mcp_continuation_rule_name(lower: &str) -> bool {
    let name = lower.strip_suffix(".0").unwrap_or(lower);
    let _ = name;
    // Strip an optional trailing `.<digits>` revision.
    let base = match lower.rfind('.') {
        Some(dot)
            if dot > 0
                && lower[dot + 1..].chars().all(|c| c.is_ascii_digit())
                && !lower[dot + 1..].is_empty() =>
        {
            &lower[..dot]
        }
        _ => lower,
    };
    if base == "resume" || base == "installed.resume" {
        return true;
    }
    if let Some(rest) = base.strip_suffix("__resume") {
        return rest.starts_with("installed__")
            || rest.starts_with("mcp__")
            || rest.starts_with("installed.installed__")
            || rest.starts_with("mcp.installed__");
    }
    false
}

/// TS `toolAllowsStandingApproval`.
pub fn tool_allows_standing_approval(tool_name: &str) -> bool {
    let name = tool_name.trim().to_lowercase();
    !tool_requires_explicit_approval(&name) && !is_mcp_continuation_rule_name(&name)
}

fn tool_tokens(tool_name: &str) -> Vec<String> {
    tool_name
        .split(['_', '-'])
        .filter(|token| !token.is_empty())
        .map(|token| token.to_lowercase())
        .collect()
}

/// TS `connectorToolRequiresApproval`: a declared write always asks; a
/// mutating or compound name asks; otherwise only a read-named tool is
/// free (the name check is never relaxed by a read-only hint).
pub fn connector_tool_requires_approval(tool_name: &str, read_only: Option<bool>) -> bool {
    if read_only == Some(false) {
        return true;
    }
    let tokens = tool_tokens(tool_name);
    let is_mutating = |token: &String| {
        MUTATING_TOKENS.contains(&token.as_str())
            || MUTATING_TOKENS_2.contains(&token.as_str())
            || MUTATING_TOKENS_3.contains(&token.as_str())
    };
    if tokens.iter().any(is_mutating) {
        return true;
    }
    if tokens
        .iter()
        .any(|token| token == "and" || token == "or" || token == "then")
    {
        return true;
    }
    !tokens
        .iter()
        .any(|token| READ_ONLY_TOKENS.contains(&token.as_str()))
}

/// TS `connectorKindFromToolName`: longest matching known kind wins,
/// else the app slug before a hyphen, else the first `_` segment.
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
    if let Some(kind) = matched {
        return kind;
    }
    if let Some(hyphen) = normalized.find('-')
        && hyphen > 0
    {
        let slug = &normalized[..hyphen];
        let segments: Vec<&str> = slug.split('_').collect();
        let plain = segments.len() <= 2
            && segments
                .iter()
                .all(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()));
        if plain {
            return slug.to_owned();
        }
    }
    normalized
        .split('_')
        .next()
        .unwrap_or(&normalized)
        .to_owned()
}

/// TS `parseConnectionToolRuleValue`: `connection-tool:` + JSON
/// `ScopedBatchAction` (id <= 128, path 1..=512 without control chars,
/// name 1..=160, optional nonnegative revision).
pub fn parse_connection_tool_rule_value(value: &str) -> Option<ScopedBatchAction> {
    let json = value.strip_prefix(CONNECTION_TOOL_PREFIX)?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Raw {
        connection_id: String,
        #[serde(default)]
        connection_revision: Option<i64>,
        path: String,
        connection_name: String,
    }
    let raw: Raw = serde_json::from_str(json).ok()?;
    if raw.connection_id.is_empty()
        || raw.connection_id.chars().count() > 128
        || raw.connection_id.contains('\0')
        || raw.path.is_empty()
        || raw.path.chars().count() > 512
        || raw.path.chars().any(|c| c.is_control())
        || raw.connection_name.is_empty()
        || raw.connection_name.chars().count() > 160
        || raw.connection_revision.is_some_and(|revision| revision < 0)
    {
        return None;
    }
    Some(ScopedBatchAction {
        connection_id: Id::new(raw.connection_id).ok()?,
        connection_revision: raw.connection_revision,
        path: raw.path,
        connection_name: raw.connection_name,
    })
}

/// TS `approvalRuleTargetKey`: connection paths keep case and ignore
/// the display name; other kinds lower-case the value.
pub fn approval_rule_target_key(match_kind: ActionApprovalMatchKind, match_value: &str) -> String {
    if match_kind == ActionApprovalMatchKind::ConnectionTool
        && let Some(target) = parse_connection_tool_rule_value(match_value)
    {
        return serde_json::to_string(&[target.connection_id.as_str(), target.path.as_str()])
            .expect("target key serializes");
    }
    match_value.to_lowercase()
}

fn category_matches(
    category: &str,
    tool_name: &str,
    connector_kind: &str,
    read_only: Option<bool>,
) -> bool {
    let normalized = category.to_lowercase();
    let consequential = connector_tool_requires_approval(tool_name, read_only);
    let lower_tool = tool_name.to_lowercase();
    let kind = connector_kind.to_lowercase();
    if normalized == "email" {
        if EMAIL_CONNECTOR_SLUGS.contains(&kind.as_str()) {
            return consequential;
        }
        return consequential
            && ((lower_tool.contains("send") && lower_tool.contains("mail"))
                || lower_tool.contains("gmail_send")
                || lower_tool.contains("outlook_send"));
    }
    if normalized == "purchase" {
        if PURCHASE_CONNECTOR_SLUGS.contains(&kind.as_str()) {
            return consequential;
        }
        return consequential
            && ["purchase", "pay_", "charge", "checkout", "buy_"]
                .iter()
                .any(|needle| lower_tool.contains(needle));
    }
    false
}

fn site_rule_covers(rule: &ActionApprovalRule, site: &str, tool_name: Option<&str>) -> bool {
    let value = rule.match_value.to_lowercase();
    if value != ANY_SITE_RULE_VALUE {
        return value == site.to_lowercase();
    }
    // An every-site allow covers only fetches; a block or ask covers all.
    rule.effect != ActionApprovalEffect::AlwaysAllow
        || tool_name.is_some_and(|tool| tool.eq_ignore_ascii_case("web_fetch"))
}

/// TS `siteAlwaysAllowed`.
pub fn site_always_allowed(
    rules: &[ActionApprovalRule],
    site: &str,
    tool_name: Option<&str>,
) -> bool {
    rules.iter().any(|rule| {
        rule.effect == ActionApprovalEffect::AlwaysAllow
            && rule.match_kind == ActionApprovalMatchKind::Site
            && site_rule_covers(rule, site, tool_name)
    })
}

fn rule_matches(
    rule: &ActionApprovalRule,
    tool_name: &str,
    connector_kind: &str,
    read_only: Option<bool>,
    site: Option<&str>,
) -> bool {
    if rule.effect == ActionApprovalEffect::Deny
        && rule.match_kind != ActionApprovalMatchKind::Site
        && COMPOSIO_CODE_TOOLS.contains(&tool_name.to_lowercase().as_str())
    {
        return true;
    }
    let value = rule.match_value.to_lowercase();
    match rule.match_kind {
        ActionApprovalMatchKind::Site => {
            site.is_some_and(|site| site_rule_covers(rule, site, Some(tool_name)))
        }
        ActionApprovalMatchKind::Tool => tool_name.to_lowercase() == value,
        ActionApprovalMatchKind::Connector => connector_kind.to_lowercase() == value,
        ActionApprovalMatchKind::Category => {
            category_matches(&rule.match_value, tool_name, connector_kind, read_only)
        }
        ActionApprovalMatchKind::ConnectionTool => false,
    }
}

fn rule_specificity(rule: &ActionApprovalRule) -> u8 {
    match rule.match_kind {
        ActionApprovalMatchKind::Site => {
            if rule.match_value == ANY_SITE_RULE_VALUE {
                3
            } else {
                4
            }
        }
        ActionApprovalMatchKind::ConnectionTool => 4,
        ActionApprovalMatchKind::Tool => 3,
        ActionApprovalMatchKind::Connector => 2,
        ActionApprovalMatchKind::Category => 1,
    }
}

/// TS `approvalModeFromPreference`: skip wins, then enabled is auto.
pub fn approval_mode_from_preference(enabled: bool, skip_approvals: bool) -> ApprovalMode {
    if skip_approvals {
        ApprovalMode::Never
    } else if enabled {
        ApprovalMode::Auto
    } else {
        ApprovalMode::Ask
    }
}

/// TS `approvalPreferenceFromMode`.
pub fn approval_preference_from_mode(mode: ApprovalMode) -> (bool, bool) {
    (mode == ApprovalMode::Auto, mode == ApprovalMode::Never)
}

/// Inputs to `resolveActionApprovalDetail` (TS `input` object).
pub struct ResolveApprovalInput<'a> {
    pub tool_name: &'a str,
    pub tool_aliases: &'a [String],
    pub connector_kind: Option<&'a str>,
    pub read_only: Option<bool>,
    pub site: Option<&'a str>,
    pub connection_id: Option<&'a str>,
    pub connection_revision: Option<i64>,
    pub rules: &'a [ActionApprovalRule],
}

/// TS `ActionApprovalResolved`.
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalResolution {
    /// `"ask"` | `"allow"` | `"deny"`.
    pub decision: &'static str,
    /// `"deny"` | `"stale_connection"` | `"require_approval"` |
    /// `"always_allow"` | `"default"`.
    pub source: &'static str,
    pub matching_rules: Vec<ActionApprovalRule>,
    pub decisive_rules: Vec<ActionApprovalRule>,
}

/// TS `resolveActionApprovalDetail` precedence: a block always wins
/// (most specific block is decisive); a stale connection allow asks;
/// otherwise the most specific match decides and a require-approval at
/// the top specificity beats an always-allow there.
pub fn resolve_action_approval_detail(input: ResolveApprovalInput<'_>) -> ApprovalResolution {
    let connector_kind = input
        .connector_kind
        .map(str::to_owned)
        .unwrap_or_else(|| connector_kind_from_tool_name(input.tool_name, &[]));
    let mut stale_allows: Vec<ActionApprovalRule> = Vec::new();
    let matching_rules: Vec<ActionApprovalRule> = input
        .rules
        .iter()
        .filter(|rule| {
            if rule.match_kind == ActionApprovalMatchKind::ConnectionTool {
                let Some(target) = parse_connection_tool_rule_value(&rule.match_value) else {
                    return false;
                };
                if Some(target.connection_id.as_str()) != input.connection_id
                    || target.path != input.tool_name
                {
                    return false;
                }
                if rule.effect == ActionApprovalEffect::AlwaysAllow
                    && target.connection_revision != input.connection_revision
                {
                    stale_allows.push((*rule).clone());
                }
                return true;
            }
            if input.connection_id.is_some() && rule.effect == ActionApprovalEffect::AlwaysAllow {
                return false;
            }
            rule_matches(
                rule,
                input.tool_name,
                &connector_kind,
                input.read_only,
                input.site,
            ) || (rule.match_kind == ActionApprovalMatchKind::Tool
                && input
                    .tool_aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(&rule.match_value)))
        })
        .cloned()
        .collect();
    if matching_rules.is_empty() {
        return ApprovalResolution {
            decision: "allow",
            source: "default",
            matching_rules,
            decisive_rules: Vec::new(),
        };
    }
    let denying: Vec<ActionApprovalRule> = matching_rules
        .iter()
        .filter(|rule| rule.effect == ActionApprovalEffect::Deny)
        .cloned()
        .collect();
    if !denying.is_empty() {
        let highest = denying.iter().map(rule_specificity).max().unwrap_or(0);
        return ApprovalResolution {
            decision: "deny",
            source: "deny",
            matching_rules,
            decisive_rules: denying
                .into_iter()
                .filter(|rule| rule_specificity(rule) == highest)
                .collect(),
        };
    }
    if !stale_allows.is_empty() {
        return ApprovalResolution {
            decision: "ask",
            source: "stale_connection",
            matching_rules,
            decisive_rules: stale_allows,
        };
    }
    let highest = matching_rules
        .iter()
        .map(rule_specificity)
        .max()
        .unwrap_or(0);
    let asking: Vec<ActionApprovalRule> = matching_rules
        .iter()
        .filter(|rule| {
            rule_specificity(rule) == highest
                && rule.effect == ActionApprovalEffect::RequireApproval
        })
        .cloned()
        .collect();
    if !asking.is_empty() {
        return ApprovalResolution {
            decision: "ask",
            source: "require_approval",
            matching_rules,
            decisive_rules: asking,
        };
    }
    ApprovalResolution {
        decision: "allow",
        source: "always_allow",
        matching_rules,
        decisive_rules: Vec::new(),
    }
}

/// TS `resolveActionApproval`: decision only.
pub fn resolve_action_approval(input: ResolveApprovalInput<'_>) -> &'static str {
    resolve_action_approval_detail(input).decision
}

// ---------------------------------------------------------------------
// Routine watch config (contracts routines/routine-watch.ts refinements)
// ---------------------------------------------------------------------

fn watch_bad_request(message: impl Into<String>) -> RpcError {
    RpcError::bad_request(message)
}

fn mcp_arguments_within_budget(value: &Value) -> bool {
    fn visit(value: &Value, depth: usize, budget: &mut i64) -> bool {
        *budget -= match value {
            Value::String(text) => text.chars().count() as i64 + 1,
            _ => 1,
        };
        if *budget < 0 || depth > MAX_MCP_ARGUMENT_DEPTH {
            return false;
        }
        match value {
            Value::Array(items) => items.iter().all(|item| visit(item, depth + 1, budget)),
            Value::Object(map) => map.iter().all(|(key, item)| {
                *budget -= key.chars().count() as i64;
                *budget >= 0 && visit(item, depth + 1, budget)
            }),
            _ => true,
        }
    }
    let mut budget = MAX_MCP_ARGUMENT_BYTES as i64;
    // Top-level arguments must be an object per the TS pipe to a record.
    value.is_object() && visit(value, 0, &mut budget) && budget >= 0
}

/// Validate one `RoutineWatch` the way the TS `RoutineWatchSchema`
/// superRefine and field bounds do (the server-side half of
/// `validateWatch` in routes/routines.ts that needs no computer or
/// connector). `everyMinutes` must be 5..=1440 (5m to 1d).
pub fn validate_routine_watch(watch: &RoutineWatch) -> Result<(), RpcError> {
    if !(5..=1440).contains(&watch.every_minutes) {
        return Err(watch_bad_request(format!(
            "routines.watch: everyMinutes must be between 5 and 1440, got {}",
            watch.every_minutes
        )));
    }
    let kind = watch.kind;
    let trimmed_len = |value: &Option<String>| value.as_ref().map(|v| v.trim().chars().count());
    if kind == RoutineWatchKind::Mcp && watch.mcp_event.is_none() {
        return Err(watch_bad_request("Pick an MCP event"));
    }
    if kind == RoutineWatchKind::Files {
        match &watch.paths {
            Some(paths) if !paths.is_empty() => {
                if paths.len() > 20
                    || paths
                        .iter()
                        .any(|p| p.trim().is_empty() || p.trim().chars().count() > 500)
                {
                    return Err(watch_bad_request(
                        "routines.watch: paths must hold 1..=20 entries of 1..=500 characters",
                    ));
                }
            }
            _ => return Err(watch_bad_request("Add a file or folder to watch")),
        }
    }
    if kind == RoutineWatchKind::Command
        && !trimmed_len(&watch.command).is_some_and(|len| (1..=2000).contains(&len))
    {
        return Err(watch_bad_request("Add a command to run"));
    }
    if (kind == RoutineWatchKind::Files || kind == RoutineWatchKind::Restock)
        && watch.track.is_some()
    {
        return Err(watch_bad_request(
            "Tracked fields apply to a command, tool, or HTTP endpoint",
        ));
    }
    if kind == RoutineWatchKind::Tool
        && !trimmed_len(&watch.tool).is_some_and(|len| (1..=200).contains(&len))
    {
        return Err(watch_bad_request("Pick a tool to check"));
    }
    if kind != RoutineWatchKind::Restock && watch.variant.is_some() {
        return Err(watch_bad_request("A variant applies to a product restock"));
    }
    if watch
        .variant
        .as_ref()
        .is_some_and(|variant| variant.trim().is_empty() || variant.trim().chars().count() > 200)
    {
        return Err(watch_bad_request(
            "routines.watch: variant must hold 1..=200 characters",
        ));
    }
    if kind == RoutineWatchKind::Http || kind == RoutineWatchKind::Restock {
        let url = watch.url.as_deref().unwrap_or("").trim();
        if url.chars().count() > 2000 || !is_routine_watch_https_url(url) {
            return Err(watch_bad_request("Enter an HTTPS URL"));
        }
    }
    if let Some(track) = &watch.track
        && (track.is_empty()
            || track.len() > 5
            || track
                .iter()
                .any(|field| field.trim().is_empty() || field.trim().chars().count() > 100))
    {
        return Err(watch_bad_request(
            "routines.watch: track must hold 1..=5 entries of 1..=100 characters",
        ));
    }
    if let Some(event) = &watch.mcp_event {
        if event.name.is_empty() || event.name.chars().count() > 256 {
            return Err(watch_bad_request(
                "routines.watch: MCP event name must hold 1..=256 characters",
            ));
        }
        let arguments = Value::Object(event.arguments.clone());
        if !mcp_arguments_within_budget(&arguments) {
            return Err(watch_bad_request("MCP event arguments are too large."));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct AutoReviewPreference {
    enabled: bool,
    skip_approvals: bool,
}

impl Default for AutoReviewPreference {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_ENABLED,
            skip_approvals: DEFAULT_SKIP_APPROVALS,
        }
    }
}

#[derive(Default)]
struct Inner {
    /// Account-copy rules (`userActionApprovalRule`), creation order.
    account_rules: Vec<ActionApprovalRule>,
    /// Space-copy rules (`actionApprovalRule`), creation order.
    space_rules: Vec<ActionApprovalRule>,
    account_preference: Option<AutoReviewPreference>,
    space_preference: Option<AutoReviewPreference>,
    next_rule: u64,
}

/// In-memory approval/routines-watch store. TODO(wave-8+): swap for the
/// Postgres twins behind the same pub seams.
pub struct Routines2Store {
    inner: Mutex<Inner>,
}

impl Default for Routines2Store {
    fn default() -> Self {
        Self::new_seeded()
    }
}

fn seed_rule(
    id: &str,
    effect: ActionApprovalEffect,
    match_kind: ActionApprovalMatchKind,
    match_value: &str,
) -> ActionApprovalRule {
    ActionApprovalRule {
        id: id_of(id),
        effect,
        match_kind,
        match_value: match_value.to_owned(),
        created_at: SEED_TIME.to_owned(),
    }
}

impl Routines2Store {
    pub fn new_seeded() -> Self {
        let inner = Inner {
            account_rules: vec![
                seed_rule(
                    "approval_fixture_tool_web_fetch",
                    ActionApprovalEffect::AlwaysAllow,
                    ActionApprovalMatchKind::Tool,
                    "web_fetch",
                ),
                seed_rule(
                    "approval_fixture_site_example",
                    ActionApprovalEffect::RequireApproval,
                    ActionApprovalMatchKind::Site,
                    "example.com",
                ),
                seed_rule(
                    "approval_fixture_connector_stripe",
                    ActionApprovalEffect::Deny,
                    ActionApprovalMatchKind::Connector,
                    "stripe",
                ),
            ],
            space_rules: vec![seed_rule(
                "approval_fixture_space_internal",
                ActionApprovalEffect::AlwaysAllow,
                ActionApprovalMatchKind::Site,
                "internal.example.com",
            )],
            // Seeded Space override preference reads as Ask until set.
            space_preference: Some(AutoReviewPreference {
                enabled: false,
                skip_approvals: false,
            }),
            ..Default::default()
        };
        Self {
            inner: Mutex::new(inner),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Dispatch one procedure. BAD_REQUEST (400) for contract/validation
    /// failures, CONFLICT (409) for a changed effective target,
    /// NOT_FOUND (404) for unknown procedures.
    pub fn dispatch(
        &self,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match (domain, procedure) {
            ("approvalRules", "list") => self.approval_rules_list(input),
            ("approvalRules", "effective") => self.approval_rules_effective(input),
            ("approvalRules", "set") => self.approval_rules_set(input),
            ("approvalRules", "remove") => self.approval_rules_remove(input),
            ("autoReview", "get") => self.auto_review_get(input),
            ("autoReview", "set") => self.auto_review_set(input),
            ("routines", "mcpEventServers") => self.routines_mcp_event_servers(input),
            ("routines", "mcpEventTypes") => self.routines_mcp_event_types(input),
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScopeInput {
    #[serde(default)]
    scope: Option<SettingsScope>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BotOnlyInput {
    bot_id: Id,
}

/// Optional-scope inputs arrive as null, `{}`, or `{"scope": ...}`.
fn parse_scope_input(input: &Value, procedure: &str) -> Result<Option<SettingsScope>, RpcError> {
    if input.is_null() {
        return Ok(None);
    }
    let parsed: ScopeInput = parse(input, procedure)?;
    Ok(parsed.scope)
}

/// The copy that applies with no request and no override: the account's
/// (TS `settingsTarget` with no `spaceSettingOverride` row seeded).
fn effective_scope() -> SettingsScope {
    SettingsScope::Account
}

fn read_scope(requested: Option<SettingsScope>) -> SettingsScope {
    requested.unwrap_or_else(effective_scope)
}

/// TS `approvalWriteTarget`: an expected target must still be the
/// effective one; a named scope that disagrees with it conflicts.
fn write_target(
    requested: Option<SettingsScope>,
    expected: Option<&EffectiveApprovalTarget>,
) -> Result<SettingsScope, RpcError> {
    if let Some(expected) = expected
        && requested.is_some_and(|scope| scope != expected.scope)
    {
        return Err(rules_changed());
    }
    let effective = if expected.is_some() {
        effective_scope()
    } else {
        read_scope(requested)
    };
    if let Some(expected) = expected
        && (expected.space_id.as_str() != FIXTURE_SPACE || expected.scope != effective)
    {
        return Err(rules_changed());
    }
    Ok(effective)
}

fn rules_of(inner: &Inner, scope: SettingsScope) -> Vec<ActionApprovalRule> {
    match scope {
        SettingsScope::Account => inner.account_rules.clone(),
        SettingsScope::Space => inner.space_rules.clone(),
    }
}

fn rules_of_mut(inner: &mut Inner, scope: SettingsScope) -> &mut Vec<ActionApprovalRule> {
    match scope {
        SettingsScope::Account => &mut inner.account_rules,
        SettingsScope::Space => &mut inner.space_rules,
    }
}

fn preference_of(inner: &Inner, scope: SettingsScope) -> AutoReviewPreference {
    let stored = match scope {
        SettingsScope::Account => &inner.account_preference,
        SettingsScope::Space => &inner.space_preference,
    };
    stored.clone().unwrap_or_default()
}

fn auto_review_output(preference: &AutoReviewPreference) -> serde_json::Value {
    to_value(&rakazo_contracts::integrations::ActionAutoReviewSettings {
        mode: approval_mode_from_preference(preference.enabled, preference.skip_approvals),
        enabled: preference.enabled,
        // Offline seam: no deployment checker or user credential seeded.
        checker_available: false,
        skip_approvals: preference.skip_approvals,
    })
}

impl Routines2Store {
    fn approval_rules_list(&self, input: &Value) -> Result<Value, RpcError> {
        let scope = read_scope(parse_scope_input(input, "approvalRules.list")?);
        let inner = self.lock();
        Ok(to_value(&rules_of(&inner, scope)))
    }

    fn approval_rules_effective(&self, input: &Value) -> Result<Value, RpcError> {
        // Contract input is `z.object({})`; tolerate null/absent too.
        if !input.is_null() && !input.is_object() {
            return Err(RpcError::bad_request(
                "approvalRules.effective input is invalid",
            ));
        }
        let scope = effective_scope();
        let inner = self.lock();
        let preference = preference_of(&inner, scope);
        Ok(to_value(&ApprovalEffectiveOutput {
            target: EffectiveApprovalTarget {
                scope,
                space_id: id_of(FIXTURE_SPACE),
            },
            rules: rules_of(&inner, scope),
            mode: approval_mode_from_preference(preference.enabled, preference.skip_approvals),
        }))
    }

    fn approval_rules_set(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ApprovalRuleSetInput = parse(input, "approvalRules.set")?;
        let match_value = parsed.match_value.trim().to_owned();
        if match_value.is_empty() {
            return Err(RpcError::bad_request(
                "approvalRules.set: matchValue must not be empty",
            ));
        }
        let match_kind = match parsed.match_kind {
            ApprovalRuleSetMatchKind::Tool => ActionApprovalMatchKind::Tool,
            ApprovalRuleSetMatchKind::Connector => ActionApprovalMatchKind::Connector,
            ApprovalRuleSetMatchKind::Site => ActionApprovalMatchKind::Site,
            ApprovalRuleSetMatchKind::ConnectionTool => ActionApprovalMatchKind::ConnectionTool,
        };
        if match_kind == ActionApprovalMatchKind::ConnectionTool
            && parse_connection_tool_rule_value(&match_value).is_none()
        {
            return Err(RpcError::bad_request("Invalid connection tool"));
        }
        if parsed.effect == ActionApprovalEffect::AlwaysAllow
            && match_kind == ActionApprovalMatchKind::Tool
            && !tool_allows_standing_approval(&match_value)
        {
            return Err(RpcError::bad_request(
                "This tool requires approval each time and cannot be always allowed.",
            ));
        }
        let target = write_target(parsed.scope, parsed.expected_target.as_ref())?;
        let mut inner = self.lock();
        // Upsert on (effect, kind, exact value) inside the target copy.
        {
            let rules = rules_of_mut(&mut inner, target);
            let existing = rules
                .iter()
                .find(|rule| {
                    rule.effect == parsed.effect
                        && rule.match_kind == match_kind
                        && rule.match_value == match_value
                })
                .cloned();
            if let Some(existing) = existing {
                return Ok(to_value(&existing));
            }
            // One rule per match: drop other effects/spellings of it.
            let key = approval_rule_target_key(match_kind, &match_value);
            rules.retain(|rule| {
                rule.match_kind != match_kind
                    || approval_rule_target_key(rule.match_kind, &rule.match_value) != key
            });
        }
        inner.next_rule += 1;
        let rule = ActionApprovalRule {
            id: id_of(&format!("approval_routines2_{}", inner.next_rule)),
            effect: parsed.effect,
            match_kind,
            match_value,
            created_at: now_iso(),
        };
        rules_of_mut(&mut inner, target).push(rule.clone());
        Ok(to_value(&rule))
    }

    fn approval_rules_remove(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ApprovalRuleRemoveInput = parse(input, "approvalRules.remove")?;
        let target = write_target(parsed.scope, parsed.expected_target.as_ref())?;
        let mut inner = self.lock();
        let rules = rules_of_mut(&mut inner, target);
        let before = rules.len();
        rules.retain(|rule| rule.id != parsed.id);
        if parsed.expected_target.is_some() && rules.len() == before {
            return Err(rules_changed());
        }
        Ok(json!({ "ok": true }))
    }

    fn auto_review_get(&self, input: &Value) -> Result<Value, RpcError> {
        let scope = read_scope(parse_scope_input(input, "autoReview.get")?);
        let inner = self.lock();
        Ok(auto_review_output(&preference_of(&inner, scope)))
    }

    fn auto_review_set(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: AutoReviewSetInput = parse(input, "autoReview.set")?;
        let target = write_target(parsed.scope, parsed.expected_target.as_ref())?;
        let mut inner = self.lock();
        let stored = match target {
            SettingsScope::Account => &mut inner.account_preference,
            SettingsScope::Space => &mut inner.space_preference,
        };
        let current = stored.clone().unwrap_or_default();
        // A named mode replaces the whole preference (TS ternary); the
        // legacy fields merge onto the stored/default preference.
        let next = if let Some(mode) = parsed.mode {
            let (enabled, skip_approvals) = approval_preference_from_mode(mode);
            AutoReviewPreference {
                enabled,
                skip_approvals,
            }
        } else {
            AutoReviewPreference {
                enabled: parsed.enabled.unwrap_or(current.enabled),
                skip_approvals: parsed.skip_approvals.unwrap_or(current.skip_approvals),
            }
        };
        *stored = Some(next.clone());
        Ok(auto_review_output(&next))
    }

    fn routines_mcp_event_servers(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: BotOnlyInput = parse(input, "routines.mcpEventServers")?;
        let servers: Vec<McpEventServerOutput> = match parsed.bot_id.as_str() {
            "bot_fixture_chief" => vec![
                McpEventServerOutput {
                    id: id_of("mcp_fixture_gmail"),
                    name: "Gmail".to_owned(),
                },
                McpEventServerOutput {
                    id: id_of("mcp_fixture_github"),
                    name: "GitHub".to_owned(),
                },
            ],
            "bot_fixture_helper" => vec![McpEventServerOutput {
                id: id_of("mcp_fixture_gmail"),
                name: "Gmail".to_owned(),
            }],
            _ => Vec::new(),
        };
        Ok(to_value(&servers))
    }

    fn routines_mcp_event_types(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: McpEventTypesInput = parse(input, "routines.mcpEventTypes")?;
        let types: Vec<McpRoutineEventType> =
            match (parsed.bot_id.as_str(), parsed.server_id.as_str()) {
                ("bot_fixture_chief", "mcp_fixture_gmail")
                | ("bot_fixture_helper", "mcp_fixture_gmail") => vec![
                    McpRoutineEventType {
                        name: "gmail/message_received".to_owned(),
                        title: Some("New message".to_owned()),
                        argument_names: Vec::new(),
                        required_arguments: Vec::new(),
                        accepts_arguments: false,
                        argument_fields: None,
                    },
                    McpRoutineEventType {
                        name: "gmail/label_changed".to_owned(),
                        title: Some("Label changed".to_owned()),
                        argument_names: vec!["label".to_owned()],
                        required_arguments: Vec::new(),
                        accepts_arguments: true,
                        argument_fields: None,
                    },
                ],
                ("bot_fixture_chief", "mcp_fixture_github") => vec![McpRoutineEventType {
                    name: "github/push".to_owned(),
                    title: Some("Push".to_owned()),
                    argument_names: vec!["repository".to_owned()],
                    required_arguments: Vec::new(),
                    accepts_arguments: true,
                    argument_fields: None,
                }],
                _ => Vec::new(),
            };
        Ok(to_value(&types))
    }
}

/// One static procedure route (static segments shadow the generic
/// `/rpc/{domain}/{procedure}` route in rpc.rs).
fn procedure_route(
    domain: &'static str,
    procedure: &'static str,
) -> MethodRouter<Arc<Routines2Store>> {
    post(
        move |State(store): State<Arc<Routines2Store>>, body: Bytes| async move {
            handle_envelope(&store, domain, procedure, body)
        },
    )
}

fn handle_envelope(
    store: &Arc<Routines2Store>,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    match store.dispatch(domain, procedure, &input) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// Router for the routines2 procedures with a freshly seeded store.
pub fn router() -> Router {
    router_with_store(Arc::new(Routines2Store::new_seeded()))
}

/// Router over a caller-supplied store (tests, future Postgres swap).
pub fn router_with_store(store: Arc<Routines2Store>) -> Router {
    Router::new()
        .route(
            "/rpc/approvalRules/list",
            procedure_route("approvalRules", "list"),
        )
        .route(
            "/rpc/approvalRules/effective",
            procedure_route("approvalRules", "effective"),
        )
        .route(
            "/rpc/approvalRules/set",
            procedure_route("approvalRules", "set"),
        )
        .route(
            "/rpc/approvalRules/remove",
            procedure_route("approvalRules", "remove"),
        )
        .route("/rpc/autoReview/get", procedure_route("autoReview", "get"))
        .route("/rpc/autoReview/set", procedure_route("autoReview", "set"))
        .route(
            "/rpc/routines/mcpEventServers",
            procedure_route("routines", "mcpEventServers"),
        )
        .route(
            "/rpc/routines/mcpEventTypes",
            procedure_route("routines", "mcpEventTypes"),
        )
        .with_state(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    fn test_store() -> Routines2Store {
        Routines2Store::new_seeded()
    }

    fn rule(
        effect: ActionApprovalEffect,
        kind: ActionApprovalMatchKind,
        value: &str,
    ) -> ActionApprovalRule {
        seed_rule("approval_test", effect, kind, value)
    }

    fn resolve<'a>(tool: &'a str, rules: &'a [ActionApprovalRule]) -> ApprovalResolution {
        resolve_action_approval_detail(ResolveApprovalInput {
            tool_name: tool,
            tool_aliases: &[],
            connector_kind: None,
            read_only: None,
            site: None,
            connection_id: None,
            connection_revision: None,
            rules,
        })
    }

    #[test]
    fn approval_rules_list_scopes_and_effective() {
        let store = test_store();
        let account = store.dispatch("approvalRules", "list", &json!({})).unwrap();
        let rows = account.as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["matchValue"], "web_fetch");
        assert_eq!(rows[0]["effect"], "always_allow");

        let space = store
            .dispatch("approvalRules", "list", &json!({"scope": "space"}))
            .unwrap();
        assert_eq!(space.as_array().unwrap().len(), 1);
        assert_eq!(space[0]["matchValue"], "internal.example.com");

        let effective = store
            .dispatch("approvalRules", "effective", &json!({}))
            .unwrap();
        assert_eq!(effective["target"]["scope"], "account");
        assert_eq!(effective["target"]["spaceId"], "space_fixture");
        assert_eq!(effective["mode"], "auto");
        assert_eq!(effective["rules"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn approval_rules_set_replaces_same_match_and_upserts() {
        let store = test_store();
        // Same match, new effect: the seeded web_fetch allow is replaced.
        let saved = store
            .dispatch(
                "approvalRules",
                "set",
                &json!({"effect": "deny", "matchKind": "tool", "matchValue": "WEB_FETCH"}),
            )
            .unwrap();
        assert_eq!(saved["effect"], "deny");
        assert_eq!(saved["matchValue"], "WEB_FETCH");
        let list = store
            .dispatch("approvalRules", "list", &json!(null))
            .unwrap();
        let tools: Vec<&Value> = list
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["matchKind"] == "tool")
            .collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["effect"], "deny");

        // Exact upsert returns the same row id.
        let again = store
            .dispatch(
                "approvalRules",
                "set",
                &json!({"effect": "deny", "matchKind": "tool", "matchValue": "WEB_FETCH"}),
            )
            .unwrap();
        assert_eq!(again["id"], saved["id"]);

        // Space copy is untouched by account writes.
        let space = store
            .dispatch("approvalRules", "list", &json!({"scope": "space"}))
            .unwrap();
        assert_eq!(space.as_array().unwrap().len(), 1);
    }

    #[test]
    fn approval_rules_set_validation_and_expected_target() {
        let store = test_store();
        // Explicit-approval tool cannot be always allowed.
        let err = store
            .dispatch(
                "approvalRules",
                "set",
                &json!({"effect": "always_allow", "matchKind": "tool", "matchValue": "place_call"}),
            )
            .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(err.message.contains("requires approval each time"));

        // Invalid connection_tool value.
        let err = store
            .dispatch(
                "approvalRules",
                "set",
                &json!({"effect": "deny", "matchKind": "connection_tool", "matchValue": "nope"}),
            )
            .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "Invalid connection tool");

        // Valid connection_tool value(round-trips through the prefix).
        let value = format!(
            "connection-tool:{}",
            json!({"connectionId": "conn_1", "path": "tools.send", "connectionName": "Mail"})
        );
        let saved = store
            .dispatch(
                "approvalRules",
                "set",
                &json!({"effect": "always_allow", "matchKind": "connection_tool", "matchValue": value}),
            )
            .unwrap();
        assert_eq!(saved["matchKind"], "connection_tool");

        // Stale expected target (space copy is not effective) conflicts.
        let err = store
            .dispatch(
                "approvalRules",
                "set",
                &json!({
                    "effect": "deny", "matchKind": "tool", "matchValue": "x",
                    "expectedTarget": {"scope": "space", "spaceId": "space_fixture"}
                }),
            )
            .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        assert_eq!(err.status, 409);

        // Correct expected target passes; mismatched scope conflicts.
        let ok = store
            .dispatch(
                "approvalRules",
                "set",
                &json!({
                    "effect": "deny", "matchKind": "tool", "matchValue": "x",
                    "expectedTarget": {"scope": "account", "spaceId": "space_fixture"}
                }),
            )
            .unwrap();
        assert_eq!(ok["matchValue"], "x");
        let err = store
            .dispatch(
                "approvalRules",
                "set",
                &json!({
                    "effect": "deny", "matchKind": "tool", "matchValue": "y",
                    "scope": "space",
                    "expectedTarget": {"scope": "account", "spaceId": "space_fixture"}
                }),
            )
            .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
    }

    #[test]
    fn approval_rules_remove_and_expected_target() {
        let store = test_store();
        let removed = store
            .dispatch(
                "approvalRules",
                "remove",
                &json!({"id": "approval_fixture_tool_web_fetch"}),
            )
            .unwrap();
        assert_eq!(removed, json!({"ok": true}));
        let list = store.dispatch("approvalRules", "list", &json!({})).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 2);

        // Unknown id without an expected target is a silent ok (TS).
        let silent = store
            .dispatch(
                "approvalRules",
                "remove",
                &json!({"id": "approval_missing"}),
            )
            .unwrap();
        assert_eq!(silent, json!({"ok": true}));

        // Unknown id with an expected target conflicts.
        let err = store
            .dispatch(
                "approvalRules",
                "remove",
                &json!({
                    "id": "approval_missing",
                    "expectedTarget": {"scope": "account", "spaceId": "space_fixture"}
                }),
            )
            .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
    }

    #[test]
    fn auto_review_get_set_modes_and_fields() {
        let store = test_store();
        let initial = store.dispatch("autoReview", "get", &json!({})).unwrap();
        assert_eq!(initial["mode"], "auto");
        assert_eq!(initial["enabled"], true);
        assert_eq!(initial["skipApprovals"], false);
        assert_eq!(initial["checkerAvailable"], false);

        // Seeded space copy reads as Ask.
        let space = store
            .dispatch("autoReview", "get", &json!({"scope": "space"}))
            .unwrap();
        assert_eq!(space["mode"], "ask");

        let never = store
            .dispatch("autoReview", "set", &json!({"mode": "never"}))
            .unwrap();
        assert_eq!(never["mode"], "never");
        assert_eq!(never["enabled"], false);
        assert_eq!(never["skipApprovals"], true);

        // Legacy fields merge onto the stored preference.
        let partial = store
            .dispatch("autoReview", "set", &json!({"skipApprovals": false}))
            .unwrap();
        assert_eq!(partial["mode"], "ask");
        assert_eq!(partial["enabled"], false);

        // A mode wins over legacy fields sent with it (TS ternary).
        let both = store
            .dispatch(
                "autoReview",
                "set",
                &json!({"mode": "auto", "skipApprovals": true}),
            )
            .unwrap();
        assert_eq!(both["mode"], "auto");
        assert_eq!(both["skipApprovals"], false);

        // Effective reflects the saved mode.
        let effective = store
            .dispatch("approvalRules", "effective", &json!({}))
            .unwrap();
        assert_eq!(effective["mode"], "auto");
    }

    #[test]
    fn rule_matching_precedence() {
        use ActionApprovalEffect as E;
        use ActionApprovalMatchKind as K;
        // Deny always wins, even over a more specific allow.
        let rules = vec![
            rule(E::AlwaysAllow, K::Tool, "gmail_send"),
            rule(E::Deny, K::Category, "email"),
        ];
        let resolved = resolve("gmail_send", &rules);
        assert_eq!(resolved.decision, "deny");
        assert_eq!(resolved.source, "deny");
        assert_eq!(resolved.decisive_rules.len(), 1);

        // Most specific wins: tool (3) beats connector (2).
        let rules = vec![
            rule(E::AlwaysAllow, K::Connector, "gmail"),
            rule(E::RequireApproval, K::Tool, "gmail_send"),
        ];
        let resolved = resolve_action_approval_detail(ResolveApprovalInput {
            tool_name: "gmail_send",
            tool_aliases: &[],
            connector_kind: Some("gmail"),
            read_only: None,
            site: None,
            connection_id: None,
            connection_revision: None,
            rules: &rules,
        });
        assert_eq!(resolved.decision, "ask");
        assert_eq!(resolved.source, "require_approval");

        // A specific site (4) beats a tool ask (3) for a fetch there.
        let rules = vec![
            rule(E::RequireApproval, K::Tool, "web_fetch"),
            rule(E::AlwaysAllow, K::Site, "example.com"),
        ];
        let resolved = resolve_action_approval_detail(ResolveApprovalInput {
            tool_name: "web_fetch",
            tool_aliases: &[],
            connector_kind: None,
            read_only: None,
            site: Some("example.com"),
            connection_id: None,
            connection_revision: None,
            rules: &rules,
        });
        assert_eq!(resolved.decision, "allow");
        assert!(site_always_allowed(
            &rules,
            "example.com",
            Some("web_fetch")
        ));

        // Every-site ask (3) ties a tool allow (3): ask wins the tie.
        let rules = vec![
            rule(E::AlwaysAllow, K::Tool, "web_fetch"),
            rule(E::RequireApproval, K::Site, "*"),
        ];
        let resolved = resolve_action_approval_detail(ResolveApprovalInput {
            tool_name: "web_fetch",
            tool_aliases: &[],
            connector_kind: None,
            read_only: None,
            site: Some("elsewhere.example"),
            connection_id: None,
            connection_revision: None,
            rules: &rules,
        });
        assert_eq!(resolved.decision, "ask");

        // Every-site allow covers only web_fetch, not other tools.
        let rules = vec![rule(E::AlwaysAllow, K::Site, "*")];
        assert!(site_always_allowed(
            &rules,
            "any.example",
            Some("web_fetch")
        ));
        assert!(!site_always_allowed(
            &rules,
            "any.example",
            Some("send_email")
        ));
    }

    #[test]
    fn rule_matching_connection_tool_and_composio() {
        use ActionApprovalEffect as E;
        use ActionApprovalMatchKind as K;
        let value = format!(
            "connection-tool:{}",
            json!({"connectionId": "conn_1", "path": "tools/send", "connectionName": "Mail", "connectionRevision": 3})
        );
        let rules = vec![rule(E::AlwaysAllow, K::ConnectionTool, &value)];
        // Matching revision allows.
        let resolved = resolve_action_approval_detail(ResolveApprovalInput {
            tool_name: "tools/send",
            tool_aliases: &[],
            connector_kind: None,
            read_only: None,
            site: None,
            connection_id: Some("conn_1"),
            connection_revision: Some(3),
            rules: &rules,
        });
        assert_eq!(resolved.decision, "allow");
        // Stale revision asks instead of allowing.
        let resolved = resolve_action_approval_detail(ResolveApprovalInput {
            tool_name: "tools/send",
            tool_aliases: &[],
            connector_kind: None,
            read_only: None,
            site: None,
            connection_id: Some("conn_1"),
            connection_revision: Some(4),
            rules: &rules,
        });
        assert_eq!(resolved.decision, "ask");
        assert_eq!(resolved.source, "stale_connection");
        // Non-connection allows are ignored on a connection call.
        let rules = vec![rule(E::AlwaysAllow, K::Tool, "tools/send")];
        let resolved = resolve_action_approval_detail(ResolveApprovalInput {
            tool_name: "tools/send",
            tool_aliases: &[],
            connector_kind: None,
            read_only: None,
            site: None,
            connection_id: Some("conn_1"),
            connection_revision: Some(3),
            rules: &rules,
        });
        assert_eq!(resolved.source, "default");

        // A non-site deny matches Composio code tools whatever it names.
        let rules = vec![rule(E::Deny, K::Tool, "unrelated_tool")];
        let resolved = resolve("composio_remote_bash_tool", &rules);
        assert_eq!(resolved.decision, "deny");
    }

    #[test]
    fn classifiers_standing_approval_and_connector_kind() {
        assert!(!tool_allows_standing_approval("place_call"));
        assert!(!tool_allows_standing_approval("claim_email_address"));
        assert!(!tool_allows_standing_approval("resume"));
        assert!(!tool_allows_standing_approval("mcp__gmail__resume.2"));
        assert!(tool_allows_standing_approval("web_fetch"));
        assert!(tool_requires_explicit_approval("PLACE_CALL"));

        assert_eq!(
            connector_kind_from_tool_name("gmail_send_message", &["gmail"]),
            "gmail"
        );
        assert_eq!(connector_kind_from_tool_name("gmail-send", &[]), "gmail");
        assert_eq!(connector_kind_from_tool_name("web_fetch", &[]), "web");
        assert!(connector_tool_requires_approval("gmail_send", None));
        assert!(!connector_tool_requires_approval("gmail_get_message", None));
        assert!(connector_tool_requires_approval(
            "gmail_get_message",
            Some(false)
        ));
        assert!(connector_tool_requires_approval("fetch_and_send", None));
    }

    fn watch_json(value: Value) -> RoutineWatch {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn watch_bounds_and_kind_fields() {
        use RoutineWatchKind as W;
        // everyMinutes bounds: 5m..1d inclusive.
        for minutes in [4, 0, -1, 1441] {
            let watch = watch_json(json!({
                "kind": "http", "url": "https://example.com/feed",
                "everyMinutes": minutes
            }));
            assert_eq!(watch.kind, W::Http);
            let err = validate_routine_watch(&watch).unwrap_err();
            assert_eq!(err.code, "BAD_REQUEST", "minutes={minutes}");
        }
        for minutes in [5, 15, 1440] {
            let watch = watch_json(json!({
                "kind": "http", "url": "https://example.com/feed",
                "everyMinutes": minutes
            }));
            assert!(validate_routine_watch(&watch).is_ok(), "minutes={minutes}");
        }

        // files needs paths; track does not apply to files.
        let no_paths = watch_json(json!({"kind": "files", "everyMinutes": 15}));
        assert_eq!(
            validate_routine_watch(&no_paths).unwrap_err().message,
            "Add a file or folder to watch"
        );
        let tracked_files = watch_json(json!({
            "kind": "files", "paths": ["a.txt"], "track": ["size"], "everyMinutes": 15
        }));
        assert!(
            validate_routine_watch(&tracked_files)
                .unwrap_err()
                .message
                .contains("Tracked fields")
        );

        // http needs a credential-free HTTPS URL without port/fragment.
        for url in [
            "http://example.com/feed",
            "https://user@example.com/feed",
            "https://example.com:8443/feed",
            "https://example.com/feed#frag",
        ] {
            let watch = watch_json(json!({"kind": "http", "url": url, "everyMinutes": 15}));
            assert_eq!(
                validate_routine_watch(&watch).unwrap_err().message,
                "Enter an HTTPS URL",
                "url={url}"
            );
        }

        // command/tool/mcp presence, variant only on restock.
        let empty_command = watch_json(json!({
            "kind": "command", "command": "  ", "everyMinutes": 15
        }));
        assert_eq!(
            validate_routine_watch(&empty_command).unwrap_err().message,
            "Add a command to run"
        );
        let no_tool = watch_json(json!({"kind": "tool", "everyMinutes": 15}));
        assert_eq!(
            validate_routine_watch(&no_tool).unwrap_err().message,
            "Pick a tool to check"
        );
        let no_event = watch_json(json!({"kind": "mcp", "everyMinutes": 15}));
        assert_eq!(
            validate_routine_watch(&no_event).unwrap_err().message,
            "Pick an MCP event"
        );
        let http_variant = watch_json(json!({
            "kind": "http", "url": "https://example.com/x",
            "variant": "Blue / M", "everyMinutes": 15
        }));
        assert!(
            validate_routine_watch(&http_variant)
                .unwrap_err()
                .message
                .contains("variant")
        );
        let restock = watch_json(json!({
            "kind": "restock", "url": "https://shop.example/p",
            "variant": "Blue / M", "everyMinutes": 30
        }));
        assert!(validate_routine_watch(&restock).is_ok());
    }

    #[test]
    fn routines_mcp_event_servers_and_types() {
        let store = test_store();
        let servers = store
            .dispatch(
                "routines",
                "mcpEventServers",
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap();
        assert_eq!(servers.as_array().unwrap().len(), 2);
        assert_eq!(servers[0]["name"], "Gmail");

        let unknown = store
            .dispatch(
                "routines",
                "mcpEventServers",
                &json!({"botId": "bot_unknown"}),
            )
            .unwrap();
        assert!(unknown.as_array().unwrap().is_empty());

        let types = store
            .dispatch(
                "routines",
                "mcpEventTypes",
                &json!({"botId": "bot_fixture_chief", "serverId": "mcp_fixture_gmail"}),
            )
            .unwrap();
        assert_eq!(types[0]["name"], "gmail/message_received");
        assert_eq!(types[0]["acceptsArguments"], false);

        let none = store
            .dispatch(
                "routines",
                "mcpEventTypes",
                &json!({"botId": "bot_fixture_chief", "serverId": "mcp_unknown"}),
            )
            .unwrap();
        assert!(none.as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn router_envelope_and_typed_errors() {
        let app = router();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/approvalRules/list")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":{"scope":"space"}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["json"][0]["matchValue"], "internal.example.com");

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/approvalRules/set")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"json":{"effect":"always_allow","matchKind":"tool","matchValue":"place_call"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "BAD_REQUEST");
        assert_eq!(body["status"], 400);
    }
}
