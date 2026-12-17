//! Saved-rule resolution and the action gate (TOOL-36
//! P1–P11/P13/P19): TS `action-approval.ts` — which saved
//! rule decides a call, the batch strictest-action rule,
//! site rules, and the mode gate after resolution. Pure:
//! rules and facts in, a decision out.

use serde_json::Value;

use rakazo_contracts::approval_rule_value::parse_connection_tool_rule_value;
use rakazo_contracts::integrations::{
    ActionApprovalEffect, ActionApprovalMatchKind, ActionApprovalRule, ApprovalMode,
    ALLOW_ANY_SITE_ANSWER, ANY_SITE_RULE_VALUE,
};

use crate::approvals::connector_tool_requires_approval;

const EMAIL_CONNECTOR_SLUGS: [&str; 3] = ["gmail", "outlook", "microsoft_outlook"];
const PURCHASE_CONNECTOR_SLUGS: [&str; 4] = ["stripe", "shopify", "paypal", "square"];
const COMPOSIO_CODE_TOOLS: [&str; 2] = ["composio_remote_workbench", "composio_remote_bash_tool"];
const COMPOSIO_MULTI_EXECUTE_TOOL: &str = "COMPOSIO_MULTI_EXECUTE_TOOL";

/// The decision a resolution reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleDecision {
    Ask,
    Allow,
    Deny,
}

/// Where a decision came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleSource {
    RequireApproval,
    AlwaysAllow,
    StaleConnection,
    Deny,
    Default,
}

/// One resolution: the decision, its source, and the rule
/// indices (into the caller's list) that matched and that
/// decided it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedApproval {
    pub decision: RuleDecision,
    pub source: RuleSource,
    pub matching: Vec<usize>,
    pub decisive: Vec<usize>,
}

/// The rules responsible for an ask or block; broader rules
/// that also matched are omitted so a refusal points at the
/// decisive rule. Empty for allow and default outcomes.
pub fn decisive_action_approval_rules(
    resolved: &ResolvedApproval,
    rules: &[ActionApprovalRule],
) -> Vec<usize> {
    if resolved.source != RuleSource::RequireApproval && resolved.source != RuleSource::Deny {
        return Vec::new();
    }
    let wanted = match resolved.source {
        RuleSource::RequireApproval => ActionApprovalEffect::RequireApproval,
        _ => ActionApprovalEffect::Deny,
    };
    resolved
        .decisive
        .iter()
        .copied()
        .filter(|index| rules[*index].effect == wanted)
        .collect()
}

/// The gate after rule resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateOutcome {
    Ask,
    Allow,
    Judge,
    Deny,
}

/// What the judge answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JudgeDecision {
    Pass,
    Ask,
    Error,
}

/// Map a judge outcome onto ask/allow. Errors fail closed
/// on consequential tools.
pub fn apply_judge_decision(decision: JudgeDecision, consequential: bool) -> RuleDecision {
    match decision {
        JudgeDecision::Pass => RuleDecision::Allow,
        JudgeDecision::Ask => RuleDecision::Ask,
        JudgeDecision::Error => {
            if consequential {
                RuleDecision::Ask
            } else {
                RuleDecision::Allow
            }
        }
    }
}

/// The tool a call names, as resolution sees it.
#[derive(Clone, Debug, Default)]
pub struct ToolRef<'a> {
    pub name: &'a str,
    pub aliases: &'a [&'a str],
    pub connector_kind: Option<&'a str>,
    pub read_only: Option<bool>,
    pub connection_id: Option<&'a str>,
    pub connection_revision: Option<i64>,
}

/// What one resolution is asked about.
#[derive(Clone, Debug)]
pub struct ResolveInput<'a> {
    pub tool: ToolRef<'a>,
    pub site: Option<&'a str>,
    pub rules: &'a [ActionApprovalRule],
}

fn connector_kind_from_tool_name(tool_name: &str, connector_kinds: &[&str]) -> String {
    let normalized = tool_name.to_lowercase();
    let mut matched: Option<String> = None;
    for kind in connector_kinds {
        let kind = kind.to_lowercase();
        if normalized == kind
            || normalized.starts_with(&format!("{kind}_"))
            || normalized.starts_with(&format!("{kind}-"))
        {
            let replace = match &matched {
                None => true,
                Some(current) => kind.len() > current.len(),
            };
            if replace {
                matched = Some(kind);
            }
        }
    }
    if let Some(matched) = matched {
        return matched;
    }
    if let Some(hyphen) = normalized.find('-') {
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

fn is_plain_connector_slug(slug: &str) -> bool {
    // /^[a-z0-9]+(?:_[a-z0-9]+)?$/
    let alnum = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    };
    match slug.split_once('_') {
        None => alnum(slug),
        Some((left, right)) => alnum(left) && alnum(right) && !right.contains('_'),
    }
}

fn word_segments(word: &str) -> Vec<String> {
    word.split(['_', '-'])
        .filter(|part| !part.is_empty())
        .map(|part| part.to_lowercase())
        .collect()
}

fn contains_phrase(segments: &[String], phrase: &[&str]) -> bool {
    // Regexes like /send.*mail/ over the tool name: words in
    // order with anything between. Segment-wise: `send`
    // segment before a segment starting with `mail`.
    if phrase.len() == 2 {
        let (first, second_prefix) = (phrase[0], phrase[1]);
        let mut seen_first = false;
        for segment in segments {
            if segment == first {
                seen_first = true;
            } else if seen_first && segment.starts_with(second_prefix) {
                return true;
            }
        }
        false
    } else {
        segments.iter().any(|segment| segment == phrase[0])
    }
}

fn matches_any(segments: &[String], needles: &[&str]) -> bool {
    needles.iter().any(|needle| segments.iter().any(|s| s == needle))
}

fn category_matches(
    category: &str,
    tool_name: &str,
    connector_kind: &str,
    read_only: Option<bool>,
) -> bool {
    let normalized = category.to_lowercase();
    let consequential = connector_tool_requires_approval(tool_name, read_only);
    let segments = word_segments(tool_name);
    if normalized == "email" {
        if EMAIL_CONNECTOR_SLUGS.contains(&connector_kind.to_lowercase().as_str()) {
            return consequential;
        }
        return consequential
            && (contains_phrase(&segments, &["send", "mail"])
                || matches_any(&word_segments(&tool_name.to_lowercase()), &["gmail_send", "outlook_send"]));
    }
    if normalized == "purchase" {
        if PURCHASE_CONNECTOR_SLUGS.contains(&connector_kind.to_lowercase().as_str()) {
            return consequential;
        }
        return consequential
            && (matches_any(&segments, &["purchase", "checkout", "buy"])
                || segments.iter().any(|s| s == "pay" || s == "charge"));
    }
    false
}

fn site_rule_covers(rule: &ActionApprovalRule, site: &str, tool_name: Option<&str>) -> bool {
    let value = rule.match_value.to_lowercase();
    if value != ANY_SITE_RULE_VALUE {
        return value == site;
    }
    rule.effect != ActionApprovalEffect::AlwaysAllow || tool_name == Some("web_fetch")
}

/// These send data to the site their url names, so a site
/// the run was not given is gated, and "Always allow" on a
/// card naming that site allows the site, never the tool.
pub const SITE_SENDING_TOOLS: [&str; 2] = ["web_fetch", "paid_request"];

/// Whether `tool_name` sends data to the site its url names.
pub fn site_sending_tool(tool_name: &str) -> bool {
    SITE_SENDING_TOOLS.contains(&tool_name)
}

/// Whether an always-allow rule covers this site for this
/// tool (an every-site allow covers only fetches).
pub fn site_always_allowed(rules: &[ActionApprovalRule], site: &str, tool_name: Option<&str>) -> bool {
    rules.iter().any(|rule| {
        rule.effect == ActionApprovalEffect::AlwaysAllow
            && rule.match_kind == ActionApprovalMatchKind::Site
            && site_rule_covers(rule, site, tool_name)
    })
}

/// Whether a fetch to this site may proceed: trusted sites
/// and sites with an always-allow rule go through; anything
/// else is new.
pub fn outbound_site_gate(
    site: &str,
    trusted: bool,
    rules: &[ActionApprovalRule],
    tool_name: &str,
) -> GateOutcome {
    if trusted || site_always_allowed(rules, site, Some(tool_name)) {
        GateOutcome::Allow
    } else {
        GateOutcome::Judge
    }
}

/// The site an Always allow answer saves a rule for: the
/// one the request goes to, or every site when the owner
/// allowed them all from a fetch's card.
pub fn standing_approval_site(kind: &str, request: &Value, answer: &str) -> Option<String> {
    if !site_sending_tool(kind) {
        return None;
    }
    if answer == ALLOW_ANY_SITE_ANSWER {
        return (kind == "web_fetch").then_some(ANY_SITE_RULE_VALUE.to_owned());
    }
    let url = request.get("url")?.as_str()?;
    crate::sites::url_site(url)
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
        ActionApprovalMatchKind::Site => site
            .is_some_and(|site| site_rule_covers(rule, site, Some(&tool_name.to_lowercase()))),
        ActionApprovalMatchKind::Tool => tool_name.to_lowercase() == value,
        ActionApprovalMatchKind::Connector => connector_kind.to_lowercase() == value,
        ActionApprovalMatchKind::Category => {
            category_matches(&rule.match_value, tool_name, connector_kind, read_only)
        }
        ActionApprovalMatchKind::ConnectionTool => false,
    }
}

fn rule_specificity(rule: &ActionApprovalRule) -> usize {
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

/// Deterministic rule resolution. A block always wins, so a
/// narrower allow cannot punch through it. Otherwise the
/// most specific rule decides, and `site`, the destination
/// of an outbound fetch, beats a rule for the tool.
pub fn resolve_action_approval_detail(input: &ResolveInput<'_>) -> ResolvedApproval {
    let connector_kind = input
        .tool
        .connector_kind
        .map(str::to_owned)
        .unwrap_or_else(|| connector_kind_from_tool_name(input.tool.name, &[]));
    let mut stale_allows: Vec<usize> = Vec::new();
    let mut matching: Vec<usize> = Vec::new();
    for (index, rule) in input.rules.iter().enumerate() {
        let matched = if rule.match_kind == ActionApprovalMatchKind::ConnectionTool {
            let Some(target) = parse_connection_tool_rule_value(&rule.match_value) else {
                continue;
            };
            if Some(target.connection_id.as_str()) != input.tool.connection_id
                || target.path != input.tool.name
            {
                continue;
            }
            if rule.effect == ActionApprovalEffect::AlwaysAllow
                && target.connection_revision != input.tool.connection_revision
            {
                stale_allows.push(index);
            }
            true
        } else if input.tool.connection_id.is_some()
            && rule.effect == ActionApprovalEffect::AlwaysAllow
        {
            false
        } else {
            rule_matches(rule, input.tool.name, &connector_kind, input.tool.read_only, input.site)
                || (rule.match_kind == ActionApprovalMatchKind::Tool
                    && input.tool.aliases.iter().any(|alias| {
                        alias.to_lowercase() == rule.match_value.to_lowercase()
                    }))
        };
        if matched {
            matching.push(index);
        }
    }
    if matching.is_empty() {
        return ResolvedApproval {
            decision: RuleDecision::Allow,
            source: RuleSource::Default,
            matching,
            decisive: Vec::new(),
        };
    }
    let denying: Vec<usize> = matching
        .iter()
        .copied()
        .filter(|index| input.rules[*index].effect == ActionApprovalEffect::Deny)
        .collect();
    if !denying.is_empty() {
        let highest = denying
            .iter()
            .map(|index| rule_specificity(&input.rules[*index]))
            .max()
            .unwrap_or(0);
        let decisive = denying
            .into_iter()
            .filter(|index| rule_specificity(&input.rules[*index]) == highest)
            .collect();
        return ResolvedApproval {
            decision: RuleDecision::Deny,
            source: RuleSource::Deny,
            matching,
            decisive,
        };
    }
    if !stale_allows.is_empty() {
        return ResolvedApproval {
            decision: RuleDecision::Ask,
            source: RuleSource::StaleConnection,
            matching,
            decisive: stale_allows,
        };
    }
    let highest = matching
        .iter()
        .map(|index| rule_specificity(&input.rules[*index]))
        .max()
        .unwrap_or(0);
    let asking: Vec<usize> = matching
        .iter()
        .copied()
        .filter(|index| {
            rule_specificity(&input.rules[*index]) == highest
                && input.rules[*index].effect == ActionApprovalEffect::RequireApproval
        })
        .collect();
    if !asking.is_empty() {
        return ResolvedApproval {
            decision: RuleDecision::Ask,
            source: RuleSource::RequireApproval,
            matching,
            decisive: asking,
        };
    }
    ResolvedApproval {
        decision: RuleDecision::Allow,
        source: RuleSource::AlwaysAllow,
        matching,
        decisive: Vec::new(),
    }
}

/// The decision string for one tool (`ask`/`allow`/`deny`).
pub fn resolve_action_approval(
    tool_name: &str,
    read_only: Option<bool>,
    rules: &[ActionApprovalRule],
) -> RuleDecision {
    resolve_action_approval_detail(&ResolveInput {
        tool: ToolRef {
            name: tool_name,
            read_only,
            ..Default::default()
        },
        site: None,
        rules,
    })
    .decision
}

/// A batch wrapper's rules (`force_ask` props an ask rule
/// up to a refusal to allow by rule alone).
#[derive(Clone, Debug)]
pub struct WrapperRef<'a> {
    pub tool: ToolRef<'a>,
    pub force_ask: bool,
}

/// Rules for every action one call runs. The strictest
/// action decides, so one allowed action never carries the
/// rest of a batch, and the batch is allowed by rule only
/// when each action is. `wrapper` can block every batch,
/// and may also preserve a rule that requires approval.
pub fn resolve_action_approval_for_tools(
    tools: &[ToolRef<'_>],
    wrapper: Option<&WrapperRef<'_>>,
    site: Option<&str>,
    rules: &[ActionApprovalRule],
) -> ResolvedApproval {
    let mut parts: Vec<ResolvedApproval> = tools
        .iter()
        .map(|tool| {
            resolve_action_approval_detail(&ResolveInput {
                tool: tool.clone(),
                site,
                rules,
            })
        })
        .collect();
    if let Some(wrapper) = wrapper {
        let resolved = resolve_action_approval_detail(&ResolveInput {
            tool: wrapper.tool.clone(),
            site,
            rules,
        });
        if resolved.decision == RuleDecision::Deny
            || (resolved.decision == RuleDecision::Ask && wrapper.force_ask)
        {
            parts.push(resolved);
        }
    }
    let mut matching: Vec<usize> = Vec::new();
    for part in &parts {
        for index in &part.matching {
            if !matching.contains(index) {
                matching.push(*index);
            }
        }
    }
    let strictest = parts
        .iter()
        .find(|part| part.decision == RuleDecision::Deny)
        .or_else(|| parts.iter().find(|part| part.source == RuleSource::StaleConnection))
        .or_else(|| parts.iter().find(|part| part.decision == RuleDecision::Ask));
    if let Some(strictest) = strictest {
        let mut resolved = strictest.clone();
        resolved.matching = matching;
        return resolved;
    }
    let all_allowed =
        !parts.is_empty() && parts.iter().all(|part| part.source == RuleSource::AlwaysAllow);
    ResolvedApproval {
        decision: RuleDecision::Allow,
        source: if all_allowed {
            RuleSource::AlwaysAllow
        } else {
            RuleSource::Default
        },
        matching,
        decisive: Vec::new(),
    }
}

/// The actions a batch call runs, where the shape says the
/// call names each one at `args[items][i][action]`.
/// `complete` is false when an entry names no action, or
/// the call lists none: nothing can show what it does, so
/// the call must ask.
pub fn batch_actions(
    items_key: &str,
    action_key: &str,
    accepts_single: bool,
    has_approval_scope: bool,
    args: &Value,
) -> (Vec<String>, bool) {
    let value = args.get(items_key);
    let items: Vec<Value> = match value {
        Some(Value::Array(items)) => items.clone(),
        Some(single) if accepts_single => vec![single.clone()],
        _ => Vec::new(),
    };
    let mut actions: Vec<String> = Vec::new();
    let mut complete = !items.is_empty();
    for item in &items {
        let action = item.get(action_key).and_then(Value::as_str);
        match action {
            Some(text) if !text.trim().is_empty() => {
                let action = if has_approval_scope {
                    text.to_owned()
                } else {
                    text.trim().to_owned()
                };
                if !actions.contains(&action) {
                    actions.push(action);
                }
            }
            _ => complete = false,
        }
    }
    (actions, complete)
}

fn inner_tool_slugs(args: &Value) -> Vec<String> {
    match args.get("tools") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.get("tool_slug").and_then(Value::as_str))
            .filter_map(|slug| {
                let trimmed = slug.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_uppercase())
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Whether this call repeats one of `denied`, the requests
/// a person denied for this tool earlier in the run. A file
/// attachment and a screenshot are distinct actions. A
/// Composio multi-execute repeats only when it shares an
/// inner tool slug.
pub fn repeats_denied_action(tool_name: &str, args: &Value, denied: &[Value]) -> bool {
    denied.iter().any(|request| {
        if tool_name == "attach_file" {
            let screenshot = |value: &Value| {
                value.get("screenshot") == Some(&Value::Bool(true))
            };
            return screenshot(request) == screenshot(args);
        }
        if tool_name != COMPOSIO_MULTI_EXECUTE_TOOL {
            return true;
        }
        let before = inner_tool_slugs(request);
        inner_tool_slugs(args)
            .iter()
            .any(|slug| before.contains(slug))
    })
}

/// Whether a connector read still needs approval after
/// outside content entered the run.
pub fn connector_read_requires_approval(tainted: bool, connector_trusted: bool) -> bool {
    tainted && !connector_trusted
}

/// The gate after rule resolution: the approval mode alone
/// decides whether a call asks. A block refuses in every
/// mode. Never ask runs everything else without waiting
/// (the spending limit still applies), except a steerable
/// call or one needing fresh approval after the connection
/// changed. A purchase or an approval a person must give
/// asks in Ask and Auto. Otherwise an ask rule asks, and
/// anything that would ask goes to the approval model in
/// Auto, falling back to asking when no model is set up.
/// What the gate decides over: the resolution, the mode,
/// and the call facts (see `plan_action_gate`).
#[derive(Clone, Debug)]
pub struct GateInput<'a> {
    pub resolved: &'a ResolvedApproval,
    pub mode: ApprovalMode,
    /// Needs a person whatever the rules say.
    pub mandatory: bool,
    /// Never ask refuses it: the owner did not start this
    /// run, or outside content entered it.
    pub steerable: bool,
    pub consequential: bool,
    /// A call outside content may have steered; only the
    /// approval model checks it.
    pub review_only: bool,
    pub checker_configured: bool,
    /// A fetch to a site the run was not given.
    pub new_destination: bool,
    /// A click that completes a purchase.
    pub purchase: bool,
}

pub fn plan_action_gate(input: &GateInput<'_>) -> GateOutcome {
    let resolved = input.resolved;
    if resolved.decision == RuleDecision::Deny {
        return GateOutcome::Deny;
    }
    if input.mode == ApprovalMode::Never {
        return if input.steerable || resolved.source == RuleSource::StaleConnection {
            GateOutcome::Deny
        } else {
            GateOutcome::Allow
        };
    }
    if input.purchase || input.mandatory {
        return GateOutcome::Ask;
    }
    if resolved.decision == RuleDecision::Ask {
        return GateOutcome::Ask;
    }
    let review = if input.mode == ApprovalMode::Auto && input.checker_configured {
        GateOutcome::Judge
    } else {
        GateOutcome::Ask
    };
    // A rule for the whole tool is not a choice of sites, so
    // it never allows a new one; only a site rule does, and
    // that makes the site no longer new.
    if input.new_destination {
        return review;
    }
    if resolved.source == RuleSource::AlwaysAllow {
        return GateOutcome::Allow;
    }
    if input.consequential {
        return review;
    }
    if input.review_only && review == GateOutcome::Judge {
        GateOutcome::Judge
    } else {
        GateOutcome::Allow
    }
}

/// The refusal text for a watch trigger, or `None` when the
/// tool may run unattended under the rules.
pub fn watch_tool_refusal(
    tool_name: &str,
    read_only: Option<bool>,
    tool_aliases: &[&str],
    connector_kind: Option<&str>,
    rules: &[ActionApprovalRule],
) -> Option<String> {
    if read_only != Some(true) {
        return Some(format!(
            "{tool_name} can change data, so a change trigger can't run it. Pick a read-only tool."
        ));
    }
    let tool = ToolRef {
        name: tool_name,
        aliases: tool_aliases,
        connector_kind,
        read_only,
        ..Default::default()
    };
    match resolve_action_approval_detail(&ResolveInput {
        tool,
        site: None,
        rules,
    })
    .decision
    {
        RuleDecision::Deny => {
            Some(format!("{tool_name} is blocked, so a change trigger can't run it."))
        }
        RuleDecision::Ask => Some(format!(
            "{tool_name} needs approval under this space's rules, and a change check cannot ask."
        )),
        RuleDecision::Allow => None,
    }
}

/// The Markdown characters an approval card title escapes
/// in the names it shows, as a character class. Web renders
/// the title as Markdown; plain-text surfaces unescape them.
pub const CARD_TITLE_ESCAPED_CHARACTERS: &str = "[\\\\`*_[\\]<>~|]";

