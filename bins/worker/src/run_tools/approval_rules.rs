//! The `suggest_approval_rule` tool (ACC-23): offer
//! the run's person one change to their approval
//! rules. `prepare` refuses what the card should
//! never offer (R1–R11, code
//! `approval_rule_suggestion_refused`), stores the
//! shown state as the effect request, and the gate
//! always asks (K3); the approved replay writes the
//! rule only if nothing changed since (A1–A4). TS
//! source: `run-tools-approval-rules.ts`; name,
//! description, and schema word for word from
//! `builtin-fleet.tool-definition.ts`.
//!
//! Seam (build step 2): the run's loaded app tools
//! are not yet visible through the context, so R4
//! resolves built-ins and sites only and answers the
//! unknown-tool text for every other name.

use std::sync::Arc;

use serde_json::{Value, json};

use rakazo_contracts::bots_builtin::BUILTIN_TOOL_NAMES;
use rakazo_contracts::ids::Id;
use rakazo_contracts::integrations::{
    ActionApprovalEffect, ActionApprovalMatchKind, ActionApprovalRule,
    EffectiveApprovalTarget,
};
use rakazo_contracts::spaces::{SettingsScope, SpaceChangeKind};
use rakazo_contracts::integrations::ApprovalMode;
use rakazo_core::approval_rules::{
    approval_mode_from_preference, approval_rule_applies, approval_rule_label,
};
use rakazo_core::approvals::tool_allows_standing_approval;
use rakazo_core::runs::approval_rule_labels::{
    RuleChange, card_title, current_effect, looser_than,
};
use rakazo_core::sites::url_site;
use rakazo_db::approval_settings::{
    ApprovalRuleInput, ApprovalSettingsError, MemberScope,
};

use super::context::{RunToolContext, ToolDeps};
use super::registry::{Offer, ToolRegistrar, ToolSpec};
use super::reply::{ApprovalCard, PreparedCall, ToolCall, ToolError, ToolReply};

const DESCRIPTION: &str = "Offer the user one change to their approval rules: allow a tool or site without asking, always ask first, block it, or remove their rule. It only posts a card; nothing changes until they approve it. Use it only when the user asks to stop or start being asked about something, or never to do it; end with one short sentence asking them to look at the card.";

/// The runtime answers these itself, before the gate (R3).
const RUNTIME_TOOLS: [&str; 2] = ["ask_user", "request_takeover"];

const REFUSAL_CODE: &str = "approval_rule_suggestion_refused";
const CHANGED_TEXT: &str =
    "The user's approval settings changed after the card was shown. Nothing was saved.";
const NOT_APPROVED_TEXT: &str =
    "Approval rules change only after the user approves the card.";

fn refused(message: impl Into<String>) -> ToolError {
    ToolError::refused(REFUSAL_CODE, message)
}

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

fn effect_text(effect: ActionApprovalEffect) -> &'static str {
    match effect {
        ActionApprovalEffect::AlwaysAllow => "always_allow",
        ActionApprovalEffect::RequireApproval => "require_approval",
        ActionApprovalEffect::Deny => "deny",
    }
}

fn effect_of(text: &str) -> Option<ActionApprovalEffect> {
    match text {
        "always_allow" => Some(ActionApprovalEffect::AlwaysAllow),
        "require_approval" => Some(ActionApprovalEffect::RequireApproval),
        "deny" => Some(ActionApprovalEffect::Deny),
        _ => None,
    }
}

/// The `Now:` line per current state (Q:87-92).
fn now_text(now: Option<ActionApprovalEffect>) -> &'static str {
    match now {
        Some(ActionApprovalEffect::AlwaysAllow) => "your rule allows it without asking",
        Some(ActionApprovalEffect::RequireApproval) => "your rule asks first",
        Some(ActionApprovalEffect::Deny) => "your rule blocks it",
        None => "no rule; the approval mode decides",
    }
}

/// What a saved site rule does at the gate (Q:95-102).
fn site_covers(change: RuleChange) -> &'static str {
    match change {
        RuleChange::Block | RuleChange::Ask => {
            "Covers: fetching, paid requests and new routines that watch this site. Browser pages are not affected."
        }
        RuleChange::Allow => {
            "Covers: fetching and paid requests to this site, and the review of browser pages on it. Routines that watch it still ask."
        }
        RuleChange::Remove => {
            "Covers: fetching, paid requests, routines that watch this site and browser page review."
        }
    }
}

#[derive(Debug)]
struct Suggestion {
    change: RuleChange,
    tool: Option<String>,
    site: Option<String>,
    reason: Option<String>,
}

/// Parse the model-facing arguments (R1); issues read
/// as zod's, joined by a space. Refinements (the
/// exactly-one rule) run only on a clean field parse.
fn parse_suggestion(args: &Value) -> Result<Suggestion, String> {
    let Some(object) = args.as_object() else {
        return Err(format!(
            "input: Invalid input: expected object, received {}",
            received(args)
        ));
    };
    let mut issues: Vec<String> = Vec::new();
    let change = match object.get("change") {
        None => {
            issues.push("change: Invalid input: expected string, received undefined".to_owned());
            None
        }
        Some(Value::String(value)) => match RuleChange::from_wire(value) {
            Some(change) => Some(change),
            None => {
                issues.push(
                    "change: Invalid option: expected one of \"allow\"|\"ask\"|\"block\"|\"remove\""
                        .to_owned(),
                );
                None
            }
        },
        Some(other) => {
            issues.push(format!(
                "change: Invalid input: expected string, received {}",
                received(other)
            ));
            None
        }
    };
    let bounded = |key: &str, min: usize, max: usize, issues: &mut Vec<String>| {
        match object.get(key) {
            None => None,
            Some(Value::String(value)) => {
                let trimmed = value.trim().to_owned();
                let len = utf16_len(&trimmed);
                if len < min {
                    issues.push(format!(
                        "{key}: Too small: expected string to have >={min} characters"
                    ));
                } else if len > max {
                    issues.push(format!(
                        "{key}: Too big: expected string to have <={max} characters"
                    ));
                }
                Some(trimmed)
            }
            Some(other) => {
                issues.push(format!(
                    "{key}: Invalid input: expected string, received {}",
                    received(other)
                ));
                None
            }
        }
    };
    let tool = bounded("tool", 1, 200, &mut issues);
    let site = bounded("site", 1, 2_048, &mut issues);
    let reason = bounded("reason", 0, 200, &mut issues);
    for key in object.keys() {
        if !matches!(key.as_str(), "change" | "tool" | "site" | "reason") {
            issues.push(format!("input: Unrecognized key: \"{key}\""));
        }
    }
    if !issues.is_empty() {
        return Err(issues.join(" "));
    }
    if tool.is_some() == site.is_some() {
        return Err("input: Name exactly one tool or one site.".to_owned());
    }
    Ok(Suggestion {
        change: change.expect("validated above"),
        tool,
        site,
        reason,
    })
}

/// The rule value a tool name saves as and every name
/// the gate matches it by (R3/R4): a built-in by its
/// name; anything else is not a tool this bot has
/// until connector sources are visible here.
fn tool_names(tool: &str) -> Option<(String, Vec<String>)> {
    let lower = tool.to_lowercase();
    let builtin = BUILTIN_TOOL_NAMES
        .iter()
        .find(|name| **name == lower && !RUNTIME_TOOLS.contains(name))?;
    Some(((*builtin).to_owned(), vec![(*builtin).to_owned()]))
}

/// An http(s) URL or a bare host with an optional
/// port; anything else is not a site (R5).
fn site_value(site: &str) -> Option<String> {
    let lower = site.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return url_site(site);
    }
    let (host, port_ok) = match site.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, true)
        }
        _ => (site, false),
    };
    let host_ok = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_alphanumeric() || c == '.' || c == '-');
    if host_ok && (port_ok || !site.contains(':')) {
        url_site(&format!("https://{site}"))
    } else {
        None
    }
}

/// The effects a rule for this match may take (S:27-35).
fn effect_choices(
    match_kind: ActionApprovalMatchKind,
    value: &str,
) -> Vec<ActionApprovalEffect> {
    use ActionApprovalEffect::*;
    if match_kind == ActionApprovalMatchKind::Tool && !tool_allows_standing_approval(value) {
        vec![RequireApproval, Deny]
    } else {
        vec![AlwaysAllow, RequireApproval, Deny]
    }
}

fn rules_for<'a>(
    rules: &'a [ActionApprovalRule],
    match_kind: ActionApprovalMatchKind,
    names: &[String],
) -> Vec<&'a ActionApprovalRule> {
    let wanted: Vec<String> = names.iter().map(|name| name.to_lowercase()).collect();
    rules
        .iter()
        .filter(|rule| {
            rule.match_kind == match_kind
                && wanted.contains(&rule.match_value.to_lowercase())
        })
        .collect()
}

/// Sorted (matchValue, effect) pairs — the shown
/// state the card froze (R7 trap: value and effect).
fn state_of<'a>(
    rules: impl IntoIterator<Item = &'a ActionApprovalRule>,
) -> Vec<(String, &'static str)> {
    let mut state: Vec<(String, &'static str)> = rules
        .into_iter()
        .map(|rule| (rule.match_value.clone(), effect_text(rule.effect)))
        .collect();
    state.sort();
    state
}

fn storage_error(error: impl std::fmt::Display) -> ToolError {
    tracing::warn!(error = %error, "approval rule suggestion storage failed");
    ToolError::Storage
}

/// The reviewer-facing suggestion (R1–R13). On an
/// approved-head replay the stored request is what
/// runs, so preparation steps aside (TS
/// `nextApprovedTool !== name`).
fn prepare(
    ctx: Arc<RunToolContext>,
    mut prepared: PreparedCall,
) -> rakazo_adapters::types::BoxFuture<'static, Result<PreparedCall, ToolError>> {
    Box::pin(async move {
        let replay_head = ctx
            .approved_replays_snapshot()
            .first()
            .map(|replay| replay.kind == "suggest_approval_rule")
            .unwrap_or(false);
        if replay_head {
            return Ok(prepared);
        }
        let suggestion = parse_suggestion(&prepared.args).map_err(refused)?;
        let match_kind = if suggestion.tool.is_some() {
            ActionApprovalMatchKind::Tool
        } else {
            ActionApprovalMatchKind::Site
        };
        let resolved = match (&suggestion.tool, &suggestion.site) {
            (Some(tool), _) => tool_names(tool),
            (_, Some(site)) => {
                site_value(site).map(|value| (value.clone(), vec![value]))
            }
            _ => None,
        };
        let Some((match_value, names)) = resolved else {
            return Err(refused(match (&suggestion.tool, &suggestion.site) {
                (Some(tool), _) if RUNTIME_TOOLS.contains(&tool.to_lowercase().as_str()) => {
                    format!("{tool} only turns to the user, so approval rules do not apply to it.")
                }
                (Some(tool), _) => format!(
                    "{tool} is not a tool this bot has. Use the exact tool name; an app action found through the app catalog is set in that app's permissions in Settings."
                ),
                (_, Some(site)) => format!("{site} is not a web address."),
                _ => "input: Name exactly one tool or one site.".to_owned(),
            }));
        };
        let effect = suggestion.change.effect();
        // R6: the gate asks for these every time, whatever a rule says.
        let asks_every_time = names
            .iter()
            .any(|name| !effect_choices(match_kind, name).contains(&ActionApprovalEffect::AlwaysAllow));
        if let Some(effect) = effect
            && (!effect_choices(match_kind, &match_value).contains(&effect)
                || (effect == ActionApprovalEffect::AlwaysAllow && asks_every_time))
        {
            return Err(refused(format!(
                "{} asks every time, so a rule cannot allow it. Leave it as it is.",
                suggestion.tool.as_deref().unwrap_or(&match_value)
            )));
        }
        // R7: target, rules, and mode in one snapshot.
        let scope = MemberScope {
            user_id: &ctx.run.user_id,
            space_id: &ctx.run.space_id,
        };
        let (target_scope, shown_rules, preference) = {
            use sqlx::ConnectOptions as _;
            let mut tx = ctx
                .deps
                .pool
                .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .await
                .map_err(storage_error)?;
            let url = ctx.deps.pool.connect_options().to_url_lossy().to_string();
            rakazo_db::system_tx::apply_system_context(&mut tx, &url, "read approval rules")
                .await
                .map_err(storage_error)?;
            let read = rakazo_db::approval_settings::read_effective(&mut tx, &scope)
                .await
                .map_err(storage_error)?;
            tx.rollback().await.ok();
            read
        };
        let shown = rules_for(&shown_rules, match_kind, &names);
        let label = approval_rule_label(&ActionApprovalRule {
            id: Id::new("rule").expect("non-empty"),
            effect: effect.unwrap_or(ActionApprovalEffect::Deny),
            match_kind,
            match_value: match_value.clone(),
            created_at: String::new(),
        });
        if shown
            .iter()
            .any(|rule| rule.match_value.to_lowercase() != match_value.to_lowercase())
        {
            return Err(refused(format!(
                "The user's rule for {label} also covers other apps' actions with that name. Tell them to change it in Settings → Approvals."
            )));
        }
        let now = current_effect(shown.iter().map(|rule| &rule.effect));
        let mode = preference.map(|pref| {
            approval_mode_from_preference(pref.enabled, pref.skip_approvals)
        });
        // R9: Never ask honours only blocks.
        if mode == Some(ApprovalMode::Never)
            && (match effect {
                Some(effect) => !approval_rule_applies(mode, effect),
                None => now != Some(ActionApprovalEffect::Deny),
            })
        {
            return Err(refused(
                "This space never asks, so only a block rule takes effect. Tell the user to change the approval mode in Settings → Approvals instead.",
            ));
        }
        // R10: nothing would change.
        let nothing = match effect {
            None => shown.is_empty(),
            Some(effect) => now == Some(effect) && shown.len() == 1,
        };
        if nothing {
            return Err(refused(format!(
                "Nothing to change for {label}: {}. Tell the user it is already set that way.",
                now_text(now)
            )));
        }
        // R11: loosening needs the user, not outside text.
        if looser_than(effect, now) {
            let tainted = ctx.is_run_tainted().await.map_err(|error| {
                tracing::warn!(error = %error, "run taint read failed");
                ToolError::Storage
            })?;
            if tainted {
                return Err(refused(
                    "This conversation already holds tool results or outside content, so it cannot suggest loosening a rule. Tell the user they can change it in Settings → Approvals.",
                ));
            }
        }
        let why = suggestion
            .reason
            .as_deref()
            .map(|reason| ctx.redact(reason).split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        let target = EffectiveApprovalTarget {
            scope: target_scope,
            space_id: Id::new(ctx.run.space_id.clone()).expect("space id"),
        };
        let stored = json!({
            "change": suggestion.change.wire(),
            "matchKind": if match_kind == ActionApprovalMatchKind::Tool { "tool" } else { "site" },
            "matchValue": match_value,
            "names": names,
            "shown": state_of(shown.iter().copied())
                .into_iter()
                .map(|(match_value, effect)| json!({ "matchValue": match_value, "effect": effect }))
                .collect::<Vec<_>>(),
            "target": target,
        });
        // K2: the card lines, in order.
        let mut lines = vec![
            format!("Now: {}", now_text(now)),
            if target_scope == SettingsScope::Account {
                "Applies to: your bots in every Space that follows your account approvals".to_owned()
            } else {
                "Applies to: your bots in this Space".to_owned()
            },
        ];
        if match_kind == ActionApprovalMatchKind::Site {
            lines.push(site_covers(suggestion.change).to_owned());
        }
        if !why.is_empty() {
            lines.push(format!("Why: {why}"));
        }
        lines.push("You can change it later in Settings → Approvals.".to_owned());
        prepared.args = stored.clone();
        prepared.effect_request = stored;
        prepared.card = Some(ApprovalCard {
            title: card_title(suggestion.change, &label),
            lines,
        });
        prepared.held_for_approval = true;
        prepared.mandatory = true;
        Ok(prepared)
    })
}

struct Approved {
    change: RuleChange,
    match_kind: ActionApprovalMatchKind,
    match_value: String,
    names: Vec<String>,
    shown: Vec<(String, String)>,
    target: EffectiveApprovalTarget,
}

/// The stored request an approved card replays (R13/A1).
fn parse_approved(args: &Value) -> Option<Approved> {
    let object = args.as_object()?;
    let change = RuleChange::from_wire(object.get("change")?.as_str()?)?;
    let match_kind = match object.get("matchKind")?.as_str()? {
        "tool" => ActionApprovalMatchKind::Tool,
        "site" => ActionApprovalMatchKind::Site,
        _ => return None,
    };
    let match_value = object.get("matchValue")?.as_str()?;
    if match_value.is_empty() {
        return None;
    }
    let names: Vec<String> = object
        .get("names")?
        .as_array()?
        .iter()
        .map(|name| name.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    if names.is_empty() {
        return None;
    }
    let shown: Vec<(String, String)> = object
        .get("shown")?
        .as_array()?
        .iter()
        .map(|row| {
            let row = row.as_object()?;
            Some((
                row.get("matchValue")?.as_str()?.to_owned(),
                row.get("effect")?.as_str()?.to_owned(),
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    let target: EffectiveApprovalTarget =
        serde_json::from_value(object.get("target")?.clone()).ok()?;
    Some(Approved {
        change,
        match_kind,
        match_value: match_value.to_owned(),
        names,
        shown,
        target,
    })
}

fn settings_error(error: ApprovalSettingsError) -> ToolError {
    match error {
        ApprovalSettingsError::Changed => ToolError::Failed(CHANGED_TEXT.to_owned()),
        ApprovalSettingsError::Storage(inner) => storage_error(inner),
        other => ToolError::Failed(other.to_string()),
    }
}

/// Write the rule the user approved on the card
/// (A1–A4), if its rules are still what the card showed.
async fn apply_approved(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    let Some(approved) = parse_approved(&call.args) else {
        return Err(ToolError::Failed(NOT_APPROVED_TEXT.to_owned()));
    };
    if call.effect_id.is_none() || ctx.is_subagent_execution(&call.execution_id) {
        return Err(ToolError::Failed(NOT_APPROVED_TEXT.to_owned()));
    }
    let scope = MemberScope {
        user_id: &ctx.run.user_id,
        space_id: &ctx.run.space_id,
    };
    let target = approved.target.clone();
    let mut tx = ctx.begin_write().await?;
    // A2: the lock order of ACC-5, never another.
    if !rakazo_db::settings_scope::lock_space_settings(
        &mut tx,
        &ctx.run.space_id,
        &ctx.run.user_id,
    )
    .await
    .map_err(storage_error)?
    {
        return Err(ToolError::Failed("space membership not found".to_owned()));
    }
    if target.scope == SettingsScope::Account {
        rakazo_db::approval_settings::lock_account_approvals(&mut tx, &ctx.run.user_id)
            .await
            .map_err(storage_error)?;
    }
    rakazo_db::approval_settings::lock_rule(
        &mut tx,
        &scope,
        target.scope,
        approved.match_kind,
        &approved.match_value,
    )
    .await
    .map_err(storage_error)?;
    // A3: the shown rules, the copy, and the mode must
    // still be what the card showed.
    let current_rules =
        rakazo_db::approval_settings::list_rules(&mut tx, &scope, Some(target.scope))
            .await
            .map_err(storage_error)?
            .1;
    let current = rules_for(&current_rules, approved.match_kind, &approved.names);
    let current_state: Vec<(String, String)> = state_of(current.iter().copied())
        .into_iter()
        .map(|(value, effect)| (value, effect.to_owned()))
        .collect();
    let mut shown_state = approved.shown.clone();
    shown_state.sort();
    if current_state != shown_state {
        return Err(ToolError::Failed(CHANGED_TEXT.to_owned()));
    }
    let preference = rakazo_db::approval_settings::find_preference(
        &mut tx,
        &scope,
        Some(target.scope),
    )
    .await
    .map_err(storage_error)?
    .1;
    let effect = approved.change.effect();
    let mode_never = preference
        .map(|pref| approval_mode_from_preference(pref.enabled, pref.skip_approvals))
        == Some(ApprovalMode::Never);
    let now = current_effect(current.iter().map(|rule| &rule.effect));
    if mode_never
        && (match effect {
            Some(effect) => !approval_rule_applies(Some(ApprovalMode::Never), effect),
            None => now != Some(ActionApprovalEffect::Deny),
        })
    {
        return Err(ToolError::Failed(CHANGED_TEXT.to_owned()));
    }
    // A4: save with the card's target as the expectation.
    match effect {
        Some(effect) => {
            rakazo_db::approval_settings::save_rule(
                &mut tx,
                &scope,
                &ApprovalRuleInput {
                    effect,
                    match_kind: approved.match_kind,
                    match_value: approved.match_value.clone(),
                },
                None,
                Some(&target),
                false,
            )
            .await
            .map_err(settings_error)?;
        }
        None => {
            let ids: Vec<String> = current.iter().map(|rule| rule.id.as_str().to_owned()).collect();
            for id in &ids {
                rakazo_db::approval_settings::remove_rule(
                    &mut tx,
                    &scope,
                    id,
                    None,
                    Some(&target),
                )
                .await
                .map_err(settings_error)?;
            }
        }
    }
    tx.commit().await.map_err(storage_error)?;
    ctx.trust().forget_rules();
    rakazo_db::space_changes::publish(
        &ctx.deps.pool,
        &rakazo_db::space_changes::preferences_scope(&ctx.run.user_id),
        SpaceChangeKind::Preferences,
    )
    .await;
    Ok(ToolReply::new(
        json!({ "saved": true, "change": approved.change.wire() }),
    ))
}

/// Register `suggest_approval_rule`.
pub fn register(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "suggest_approval_rule",
            DESCRIPTION,
            Arc::new(|ctx, call| Box::pin(apply_approved(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "change": { "type": "string", "enum": ["allow", "ask", "block", "remove"] },
                "tool": { "type": "string", "description": "Exact tool name, built-in or app." },
                "site": { "type": "string", "description": "A site such as example.com, instead of a tool." },
                "reason": { "type": "string", "maxLength": 200, "description": "Shown on the card." },
            },
            "required": ["change"],
            "additionalProperties": false,
        });
        spec.prepare = Some(Arc::new(prepare));
        // O1: owner-started, and a person-facing trigger.
        spec.offer = Arc::new(|ctx| {
            if ctx.source.owner_started()
                && rakazo_core::runs::run_state::PERSON_RUN_TRIGGERS
                    .contains(&ctx.run.trigger.as_str())
            {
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
    fn parses_suggestion_shapes() {
        let ok = parse_suggestion(&json!({ "change": "allow", "tool": " web_fetch " })).unwrap();
        assert_eq!(ok.tool.as_deref(), Some("web_fetch"));
        assert_eq!(
            parse_suggestion(&json!({ "change": "allow", "tool": "x", "site": "y" }))
                .unwrap_err(),
            "input: Name exactly one tool or one site."
        );
        assert_eq!(
            parse_suggestion(&json!({ "change": "allow" })).unwrap_err(),
            "input: Name exactly one tool or one site."
        );
        assert!(parse_suggestion(&json!({ "change": "maybe", "tool": "x" })).is_err());
        assert!(parse_suggestion(&json!({ "change": "allow", "tool": "" })).is_err());
        assert!(parse_suggestion(&json!({ "change": "allow", "tool": "x", "nope": 1 })).is_err());
    }

    #[test]
    fn sites_read_as_hosts() {
        assert_eq!(site_value("example.com").as_deref(), Some("example.com"));
        assert_eq!(
            site_value("https://Sub.Example.COM:8443/path?q=1").as_deref(),
            Some("example.com")
        );
        assert_eq!(site_value("example.com:8080").as_deref(), Some("example.com"));
        assert_eq!(site_value("not a host"), None);
        assert_eq!(site_value("https://"), None);
        assert_eq!(site_value("a b.com"), None);
    }

    #[test]
    fn builtin_lookup_is_case_insensitive_but_not_runtime() {
        assert_eq!(tool_names("WEB_FETCH").unwrap().0, "web_fetch");
        assert!(tool_names("ask_user").is_none());
        assert!(tool_names("no_such_tool").is_none());
    }
}
