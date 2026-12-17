//! The approval card block (TOOL-5 T5-21): title,
//! redacted detail lines, site, and actions — built
//! from the resolved request, never the raw model
//! text alone. TS: `approvals/approval-ask.ts`
//! (`buildApprovalAskBlock` and its helpers).

use serde_json::{Map, Value, json};

use rakazo_contracts::integrations::ALWAYS_ALLOW_BATCH_LABEL;
use rakazo_core::approval_policy::site_sending_tool;
use rakazo_core::approval_rules::connection_tool_action_label;
use rakazo_core::approvals::tool_allows_standing_approval;
use rakazo_core::secret_values::redact_secrets;
use rakazo_core::sites::url_site;

use super::decide::CardPending;
use super::draft::outgoing_draft_for_approval;

/// TS `MAX_APPROVAL_SUMMARY_LENGTH`.
pub const MAX_APPROVAL_SUMMARY_LENGTH: usize = 500;
/// TS `MAX_APPROVAL_DETAIL_LENGTH`.
pub const MAX_APPROVAL_DETAIL_LENGTH: usize = 4_000;

/// TS `BOT_INSTRUCTIONS_MAX_LENGTH` + summary allowance.
const CHILD_INSTRUCTIONS_DETAIL: usize = 12_000 + MAX_APPROVAL_SUMMARY_LENGTH;
/// TS `TEAM_CHAT_RULES_MAX_LENGTH` + detail allowance.
const UPDATE_BOT_DETAIL: usize = 12_000 + MAX_APPROVAL_DETAIL_LENGTH;

/// The card inputs the pause consumer resolves.
pub struct CardBuild<'a> {
    pub pending: &'a CardPending,
    pub secrets: &'a [String],
    pub bot_id: &'a str,
    /// The gate allows a draft preview (owner-started,
    /// unmessaged, ungrouped thread).
    pub allow_outgoing_draft: bool,
}

/// TS `approvalDetailLength`.
fn approval_detail_length(tool_name: &str) -> usize {
    if tool_name == "set_child_instructions" {
        CHILD_INSTRUCTIONS_DETAIL
    } else if tool_name == "update_bot" {
        UPDATE_BOT_DETAIL
    } else {
        MAX_APPROVAL_DETAIL_LENGTH
    }
}

/// TS `truncate` (char-boundary safe ellipsis cut).
pub fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_owned();
    }
    if max == 0 {
        return "…".to_owned();
    }
    let capped: String = value.chars().take(max - 1).collect();
    format!("{capped}…")
}

fn redact(text: &str, secrets: &[String]) -> String {
    redact_secrets(text, secrets)
}

/// The batch shape from the route JSON.
struct BatchShape {
    items: String,
    action: String,
    arguments: String,
    accepts_single: bool,
    connection_name: Option<String>,
    scoped: bool,
}

fn batch_shape(route: Option<&Value>) -> Option<BatchShape> {
    let batch = route.and_then(|route| route.get("batch"))?;
    let scope = batch.get("approvalScope");
    Some(BatchShape {
        items: batch.get("items").and_then(Value::as_str).unwrap_or_default().to_owned(),
        action: batch.get("action").and_then(Value::as_str).unwrap_or_default().to_owned(),
        arguments: batch.get("arguments").and_then(Value::as_str).unwrap_or_default().to_owned(),
        accepts_single: batch.get("acceptsSingle").and_then(Value::as_bool).unwrap_or(false),
        connection_name: scope
            .and_then(|scope| scope.get("connectionName"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        scoped: scope.is_some(),
    })
}

/// Build the pending approval card block.
pub fn build_approval_block(build: &CardBuild<'_>) -> Value {
    let pending = build.pending;
    let facts = &pending.facts;
    let name = pending.name.as_str();
    let args = &pending.args;
    let secrets = build.secrets;
    let once_only = !tool_allows_standing_approval(name)
        || facts.asks_every_time
        || facts.explicit_approval
        || facts.attaches_screenshot;
    let review_reason = pending
        .review_reason
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());

    // Outgoing draft preview.
    if build.allow_outgoing_draft
        && let Some(draft) =
            outgoing_draft_for_approval(facts.route.as_ref(), args, secrets)
    {
        let mut block = json!({
            "kind": "ask",
            "approvalEffectId": pending.row_id,
            "text": draft.source,
            "outgoingDraft": serde_json::to_value(&draft).unwrap_or(Value::Null),
            "status": "pending",
            "actions": [
                {"id": "allow", "label": if matches!(draft.values, rakazo_contracts::integrations::OutgoingDraftValues::Post { .. }) { "Post" } else { "Send" }},
                {"id": "deny", "label": "Discard"},
            ],
        });
        if let Some(reason) = review_reason {
            block["detail"] = json!(truncate(&redact(reason, secrets), MAX_APPROVAL_DETAIL_LENGTH));
        }
        return block;
    }

    // Fleet summary from the resolved request.
    if let Some(summary) = &pending.card {
        // TS leads the detail with the review reason only
        // on a routine-update card; that seam is not built
        // yet, so summary cards carry lines only.
        let _ = review_reason;
        let lines_text = truncate(
            &redact(&summary.lines.join("\n"), secrets),
            approval_detail_length(name),
        );
        let detail = lines_text;
        let actions = if once_only {
            vec![
                json!({"id": "allow", "label": if matches!(name, "set_child_instructions" | "suggest_approval_rule") { "Apply now" } else { "Allow once" }}),
                json!({"id": "deny", "label": "Deny"}),
            ]
        } else {
            vec![
                json!({"id": "allow", "label": "Allow once"}),
                json!({"id": "always", "label": "Always allow this tool"}),
                json!({"id": "deny", "label": "Deny"}),
            ]
        };
        return json!({
            "kind": "ask",
            "approvalEffectId": pending.row_id,
            "text": truncate(&redact(&summary.title, secrets), MAX_APPROVAL_SUMMARY_LENGTH),
            "detail": detail,
            "detailFormat": if name == "set_child_instructions" { "code" } else { "text" },
            "status": "pending",
            "actions": actions,
        });
    }

    if name == "respond_agent_connection" {
        let display = sanitize_messaging_label(&string_arg(args, "requester_name", "agent"));
        let display = escape_card_title(&display);
        let verb = if args.get("accept") == Some(&Value::Bool(true)) { "Approve" } else { "Decline" };
        let provider = messaging_provider_name(&string_arg(args, "requester_provider", ""));
        let address = string_arg(args, "requester_address", "").replace(['\r', '\n'], " ");
        return json!({
            "kind": "ask",
            "approvalEffectId": pending.row_id,
            "text": redact(&format!("{verb} connection with “{display}”?"), secrets),
            "detail": redact(&format!("{provider}: {address}"), secrets),
            "detailFormat": "text",
            "status": "pending",
            "actions": [
                {"id": "allow", "label": "Allow once"},
                {"id": "deny", "label": "Deny"},
            ],
        });
    }

    if name == "update_bot"
        && args.get("previousInstructions").and_then(Value::as_str).is_some()
    {
        let before = redact(args.get("previousInstructions").and_then(Value::as_str).unwrap_or_default(), secrets);
        let after = redact(args.get("instructions").and_then(Value::as_str).unwrap_or_default(), secrets);
        let reason = redact(args.get("reason").and_then(Value::as_str).unwrap_or_default(), secrets);
        return json!({
            "kind": "ask",
            "approvalEffectId": pending.row_id,
            "text": "Update instructions?",
            "detail": instruction_update_diff(&before, &after),
            "instructionUpdate": {"botId": build.bot_id, "before": before, "after": after, "reason": reason},
            "detailFormat": "code",
            "status": "pending",
            "actions": [
                {"id": "allow", "label": "Apply"},
                {"id": "deny", "label": "Dismiss"},
            ],
        });
    }

    if USER_COMPUTER_SCREEN_TOOLS.contains(&name) {
        let app_raw = args.get("app").map(value_text).unwrap_or_default();
        let app = escape_card_title(&user_computer_app_name(&app_raw));
        let steps: Vec<String> = args
            .get("actions")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(screen_action_line).collect())
            .unwrap_or_default();
        let mut block = json!({
            "kind": "ask",
            "approvalEffectId": pending.row_id,
            "text": format!("Use {} on your computer?", if app.is_empty() { "an app".to_owned() } else { app }),
            "status": "pending",
            "actions": [
                {"id": "allow", "label": "Allow in this space"},
                {"id": "deny", "label": "Deny"},
            ],
        });
        if !steps.is_empty() {
            block["detail"] = json!(truncate(&redact(&steps.join("\n"), secrets), MAX_APPROVAL_DETAIL_LENGTH));
            block["detailFormat"] = json!("code");
        }
        return block;
    }

    if name == "user_computer_shell" {
        let cwd = args
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| format!("cd {text}\n"))
            .unwrap_or_default();
        let command = args.get("command").map(value_text).unwrap_or_default();
        return json!({
            "kind": "ask",
            "approvalEffectId": pending.row_id,
            "text": "Run on your computer?",
            "detail": truncate(&redact(&format!("{cwd}{command}"), secrets), MAX_APPROVAL_DETAIL_LENGTH),
            "detailFormat": "code",
            "status": "pending",
            "actions": [
                {"id": "allow", "label": "Allow in this space"},
                {"id": "deny", "label": "Deny"},
            ],
        });
    }

    // Default branch.
    let fetch_site = web_fetch_site(name, args);
    let shape = batch_shape(facts.route.as_ref());
    let scoped_actions: Vec<String> = match (&shape, &facts.batch) {
        (Some(shape), Some(batch)) if shape.scoped => batch.actions.clone(),
        _ => Vec::new(),
    };
    let scope_preview = match &shape {
        Some(shape) if shape.scoped => {
            let mut parts: Vec<String> = Vec::new();
            if let Some(connection) = &shape.connection_name {
                parts.push(connection.clone());
            }
            parts.extend(scoped_actions.iter().cloned());
            let joined = parts.join("\n");
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    };
    let summary = describe_approval_action(name, args, shape.as_ref(), facts, secrets);
    let detail = format_approval_detail(name, args, review_reason, shape.as_ref(), secrets, scope_preview.as_deref());
    let safe_detail = detail.map(|text| truncate(&redact(&text, secrets), MAX_APPROVAL_DETAIL_LENGTH));
    let full_scope_shown = match (&scope_preview, &safe_detail) {
        (None, _) => true,
        (Some(preview), Some(detail)) => detail.starts_with(preview.as_str()),
        (Some(_), None) => false,
    };
    let title = if name == "create_space" {
        format!("{summary}?")
    } else {
        format!("Allow {summary}?")
    };
    let mut block = json!({
        "kind": "ask",
        "approvalEffectId": pending.row_id,
        "text": truncate(&redact(&title, secrets), MAX_APPROVAL_SUMMARY_LENGTH),
        "status": "pending",
    });
    if let Some(detail) = &safe_detail {
        block["detail"] = json!(detail);
    }
    if let Some(site) = &fetch_site {
        block["site"] = json!(site);
    }
    if name == "web_fetch" && fetch_site.is_some() && !once_only && full_scope_shown {
        block["anySite"] = json!(true);
    }
    block["actions"] = if name == "create_space" {
        json!([
            {"id": "allow", "label": "Create space", "outcome": "created"},
            {"id": "deny", "label": "Cancel", "outcome": "cancelled"},
        ])
    } else if once_only || !full_scope_shown {
        json!([
            {"id": "allow", "label": "Allow once"},
            {"id": "deny", "label": "Deny"},
        ])
    } else {
        let always_label = match &fetch_site {
            Some(site) => format!("Always allow {site}"),
            None if scoped_actions.len() > 1 => ALWAYS_ALLOW_BATCH_LABEL.to_owned(),
            None => "Always allow this tool".to_owned(),
        };
        json!([
            {"id": "allow", "label": "Allow once"},
            {"id": "always", "label": always_label},
            {"id": "deny", "label": "Deny"},
        ])
    };
    block
}

const USER_COMPUTER_SCREEN_TOOLS: [&str; 2] = ["user_computer_observe", "user_computer_act"];

fn string_arg(args: &Value, key: &str, fallback: &str) -> String {
    args.get(key)
        .map(value_text)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

/// TS `String(value ?? "")` for the scalar shapes cards read.
fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// TS `sanitizeMessagingLabel`.
fn sanitize_messaging_label(value: &str) -> String {
    let stripped: String = value
        .chars()
        .filter(|ch| !matches!(ch, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{061c}'))
        .collect();
    let replaced: String = stripped
        .chars()
        .map(|ch| if matches!(ch, '\r' | '\n' | '"' | '[' | ']') { ' ' } else { ch })
        .collect();
    replaced.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(64).collect()
}

/// TS `messagingProviderName`.
fn messaging_provider_name(provider: &str) -> String {
    let named = |prefix: &str, label: &str| -> Option<String> {
        provider
            .strip_prefix(prefix)
            .filter(|rest| !rest.is_empty())
            .map(|rest| format!("{label} ({rest})"))
    };
    if let Some(name) = named("telegram-", "Telegram") {
        return name;
    }
    if let Some(name) = named("photon-", "iMessage") {
        return name;
    }
    match provider {
        "sendblue" | "linq" => "iMessage".to_owned(),
        "linq-whatsapp" => "WhatsApp".to_owned(),
        "slack" => "Slack".to_owned(),
        "whatsapp" => "WhatsApp".to_owned(),
        "telegram" => "Telegram".to_owned(),
        "lark" => "Feishu".to_owned(),
        "photon" => "iMessage (Photon)".to_owned(),
        "teams" => "Microsoft Teams".to_owned(),
        other => other.to_owned(),
    }
}

/// TS card-title escaping (CARD_TITLE_ESCAPED_CHARACTERS are the markdown chars).
fn escape_card_title(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if matches!(ch, '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '~' | '|') {
                format!("\\{ch}")
            } else {
                ch.to_string()
            }
        })
        .collect()
}

/// TS `userComputerAppName`.
fn user_computer_app_name(value: &str) -> String {
    let filtered: String = value
        .chars()
        .filter(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '.' | '&' | '\'' | '+' | '-'))
        .collect();
    filtered.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect()
}

fn web_fetch_site(tool_name: &str, args: &Value) -> Option<String> {
    (site_sending_tool(tool_name)
        && args.get("url").and_then(Value::as_str).is_some())
    .then(|| args.get("url").and_then(Value::as_str).and_then(url_site))
    .flatten()
}

/// A tool or action name as words (TS `readableToolName`).
pub fn readable_tool_name(name: &str) -> String {
    let without_ns = name
        .strip_prefix("mcp__")
        .unwrap_or(name);
    let without_install = match without_ns.strip_prefix("installed__") {
        Some(rest) => rest.split_once("__").map(|(_, tail)| tail).unwrap_or(rest),
        None => without_ns,
    };
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut prev: Option<char> = None;
    for ch in without_install.chars() {
        if matches!(ch, ' ' | '_' | '.' | '-') {
            if !current.is_empty() {
                let lower: String = current.chars().flat_map(|c| c.to_lowercase()).collect();
                words.push(lower);
                current.clear();
            }
            prev = Some(ch);
            continue;
        }
        if ch.is_uppercase()
            && !current.is_empty()
            && prev.is_some_and(|p| p.is_lowercase() || p.is_ascii_digit())
        {
            let lower: String = current.chars().flat_map(|c| c.to_lowercase()).collect();
            words.push(lower);
            current = String::new();
        }
        current.push(ch);
        prev = Some(ch);
    }
    if !current.is_empty() {
        let lower: String = current.chars().flat_map(|c| c.to_lowercase()).collect();
        words.push(lower);
    }
    if words.is_empty() {
        return name.to_owned();
    }
    let text = words.join(" ");
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => name.to_owned(),
    }
}

fn readable_argument_name(key: &str) -> String {
    readable_tool_name(key)
        .split(' ')
        .map(|word| match word.to_lowercase().as_str() {
            "id" | "ids" | "url" | "urls" => word.to_uppercase(),
            _ => word.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn pick_scope_label(args: &Value) -> Option<String> {
    for key in ["to", "title", "collection", "subject", "amount"] {
        if let Some(value) = args.get(key)
            && !value.is_null()
        {
            let text = value_text(value);
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn batch_action_names(
    args: &Value,
    shape: Option<&BatchShape>,
    facts_secrets: &[String],
) -> Option<String> {
    let shape = shape?;
    let batch = super::facts::batch_actions(
        &shape.items,
        &shape.action,
        shape.accepts_single,
        shape.scoped,
        args,
    );
    if batch.actions.is_empty() {
        return None;
    }
    let mut names: Vec<String> = batch
        .actions
        .iter()
        .map(|action| {
            let shown = redact(action, facts_secrets);
            if shape.scoped {
                connection_tool_action_label(&shown)
            } else {
                readable_tool_name(&shown)
            }
        })
        .collect();
    if !batch.complete {
        names.push("…".to_owned());
    }
    Some(names.join(", "))
}

fn describe_approval_action(
    tool_name: &str,
    args: &Value,
    shape: Option<&BatchShape>,
    facts: &super::facts::CallFacts,
    secrets: &[String],
) -> String {
    let _ = facts;
    if let Some(batch_name) = batch_action_names(args, shape, secrets) {
        return batch_name;
    }
    if tool_name == "archive_bot" {
        let name = args
            .get("confirm_name")
            .or_else(|| args.get("confirmName"))
            .map(value_text)
            .filter(|text| !text.is_empty());
        return match name {
            Some(name) => format!("Archive bot ({name})"),
            None => "Archive bot".to_owned(),
        };
    }
    if tool_name == "create_space" {
        let name = args
            .get("name")
            .map(value_text)
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "Untitled".to_owned());
        return format!("Create space “{name}”");
    }
    if tool_name == "attach_file" && args.get("screenshot") == Some(&Value::Bool(true)) {
        return "sharing a screenshot of the bot's full display in this chat".to_owned();
    }
    let target = web_fetch_site(tool_name, args).or_else(|| pick_scope_label(args));
    let action = readable_tool_name(&redact(tool_name, secrets));
    match target {
        Some(target) => format!("{action} → {target}"),
        None => action,
    }
}

/// Redact every string leaf (TS `redactLeaves`).
fn redact_leaves(value: &Value, secrets: &[String]) -> Value {
    match value {
        Value::String(text) => Value::String(redact(text, secrets)),
        Value::Array(items) => Value::Array(items.iter().map(|item| redact_leaves(item, secrets)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), redact_leaves(item, secrets)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn argument_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Bool(true) => "Yes".to_owned(),
        Value::Bool(false) => "No".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::Array(items)
            if items
                .iter()
                .all(|item| item.is_null() || !item.is_object() && !item.is_array()) =>
        {
            items.iter().map(value_text).collect::<Vec<_>>().join(", ")
        }
        other => other.to_string(),
    }
}

/// First/last detail lines for argument values (TS `argumentLines`).
fn argument_lines(values: &Map<String, Value>, secrets: &[String], keys: Option<&[&str]>) -> (Vec<String>, Vec<String>) {
    let mut short: Vec<String> = Vec::new();
    let mut structured: Vec<String> = Vec::new();
    let mut last: Vec<String> = Vec::new();
    let key_list: Vec<String> = match keys {
        Some(keys) => keys.iter().map(|key| key.to_string()).collect(),
        None => values.keys().cloned().collect(),
    };
    for key in key_list {
        let Some(value) = values.get(&key) else {
            continue;
        };
        let text = argument_text(value);
        if text.is_empty() {
            continue;
        }
        let line = format!("{}: {text}", readable_argument_name(&redact(&key, secrets)));
        if text.chars().count() <= 200 {
            short.push(line);
        } else if value.is_string() {
            last.push(line);
        } else {
            structured.push(line);
        }
    }
    let mut first = short;
    first.extend(structured);
    (first, last)
}

/// A batch entry's arguments as an object (TS `objectArguments`).
fn object_arguments(value: Option<&Value>) -> Map<String, Value> {
    let parsed: Value = match value {
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or(Value::Null),
        Some(other) => other.clone(),
        None => return Map::new(),
    };
    parsed.as_object().cloned().unwrap_or_default()
}

/// Unreadable batch-entry arguments, as written (TS `unparsedArguments`).
fn unparsed_arguments(item: &Value, shape: &BatchShape) -> Option<Value> {
    if item.is_null() {
        return None;
    }
    if !item.is_object() {
        return Some(item.clone());
    }
    let value = item.get(&shape.arguments)?;
    if value.is_null() {
        return None;
    }
    match value {
        Value::String(text) if text.trim().is_empty() => None,
        Value::Array(items) if items.is_empty() => None,
        Value::Array(_) => Some(value.clone()),
        Value::Object(_) => None,
        Value::String(text) => {
            let parsed: Result<Value, _> = serde_json::from_str(text);
            match parsed {
                Ok(parsed) if parsed.is_object() => None,
                _ => Some(value.clone()),
            }
        }
        other => Some(other.clone()),
    }
}

/// Redact written (possibly JSON-escaped) text (TS `redactWritten`).
fn redact_written(value: &Value, secrets: &[String]) -> String {
    let text = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let mut forms: Vec<String> = Vec::new();
    for secret in secrets {
        let escaped = serde_json::to_string(secret)
            .unwrap_or_default()
            .trim_matches('"')
            .to_owned();
        forms.push(secret.clone());
        forms.push(escaped.replace('/', "\\/"));
        forms.push(escaped);
    }
    forms.sort();
    forms.dedup();
    redact(&text, &forms)
}

fn format_approval_detail(
    tool_name: &str,
    args: &Value,
    review_reason: Option<&str>,
    shape: Option<&BatchShape>,
    secrets: &[String],
    scope_preview: Option<&str>,
) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    if let Some(preview) = scope_preview {
        lines.push(preview.to_owned());
    }
    if let Some(reason) = review_reason {
        lines.push(reason.replace(['—', '–'], "-"));
    }
    if tool_name == "create_space" {
        lines.push("Bots, groups, chats, files, memory, and integrations in this space stay separate from other spaces.".to_owned());
    }
    let shown_keys: Option<Vec<&str>> = if tool_name == "attach_file"
        && args.get("screenshot") == Some(&Value::Bool(true))
    {
        Some(vec!["name", "description"])
    } else if site_sending_tool(tool_name) {
        Some(vec!["url", "method", "headers", "body"])
    } else {
        None
    };
    let shown = |values: &Map<String, Value>| {
        let redacted = redact_leaves(&Value::Object(values.clone()), secrets);
        let redacted = redacted.as_object().cloned().unwrap_or_default();
        argument_lines(
            &redacted,
            secrets,
            shown_keys.as_deref(),
        )
    };
    if let Some(shape) = shape {
        let items_value = args.get(&shape.items);
        let items: Option<Vec<Value>> = match items_value {
            Some(Value::Array(items)) => Some(items.clone()),
            Some(single) if shape.accepts_single => Some(vec![single.clone()]),
            _ => None,
        };
        if let Some(items) = items {
            let mut entries: Vec<(String, String, Map<String, Value>, usize)> = Vec::new();
            for item in &items {
                let entry = item.as_object().cloned().unwrap_or_default();
                let raw = entry
                    .get(&shape.action)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let unparsed = unparsed_arguments(item, shape);
                let entry_args = match &unparsed {
                    Some(value) => {
                        let mut map = Map::new();
                        map.insert(
                            "arguments (unreadable)".to_owned(),
                            Value::String(redact_written(value, secrets)),
                        );
                        map
                    }
                    None => object_arguments(entry.get(&shape.arguments)),
                };
                let key = item.to_string();
                let display_name = if raw.is_empty() {
                    "…".to_owned()
                } else if shape.scoped {
                    connection_tool_action_label(&redact(&raw, secrets))
                } else {
                    readable_tool_name(&redact(&raw, secrets))
                };
                match entries.last_mut() {
                    Some(last) if last.0 == key => last.3 += 1,
                    _ => entries.push((key, display_name, entry_args, 1)),
                }
            }
            let single = entries.len() == 1
                && entries[0].3 == 1
                && entries[0].1 != "…";
            let mut groups: Vec<String> = Vec::new();
            let mut later: Vec<String> = Vec::new();
            for (_key, entry_name, entry_args, runs) in &entries {
                let (first, last) = shown(entry_args);
                if scope_preview.is_some() && *runs == 1 && first.is_empty() && last.is_empty() {
                    continue;
                }
                if single {
                    lines.extend(first);
                    lines.extend(last);
                    continue;
                }
                let heading = if *runs > 1 {
                    format!("{entry_name} ×{runs}")
                } else {
                    entry_name.clone()
                };
                let mut group = vec![heading.clone()];
                group.extend(first);
                groups.push(group.join("\n"));
                if !last.is_empty() {
                    let mut tail = vec![heading];
                    tail.extend(last);
                    later.push(tail.join("\n"));
                }
            }
            if !groups.is_empty() {
                let mut all = groups;
                all.extend(later);
                lines.push(all.join("\n\n"));
            }
        } else {
            let empty = Map::new();
            let object = args.as_object().unwrap_or(&empty);
            let (first, last) = shown(object);
            lines.extend(first);
            lines.extend(last);
        }
    } else {
        let empty = Map::new();
        let object = args.as_object().unwrap_or(&empty);
        let (first, last) = shown(object);
        lines.extend(first);
        lines.extend(last);
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn screen_action_line(value: &Value) -> String {
    let action = value.as_object().cloned().unwrap_or_default();
    let at = if let Some(element) = action.get("element") {
        format!(" [{}]", value_text(element))
    } else if action.get("x").is_some() {
        format!(" {},{}", value_text(action.get("x").unwrap()), value_text(action.get("y").unwrap_or(&Value::Null)))
    } else {
        String::new()
    };
    match action.get("kind").and_then(Value::as_str).unwrap_or_default() {
        "type" => format!("type {}{at}", serde_json::to_string(&value_text(action.get("text").unwrap_or(&Value::Null))).unwrap_or_default()),
        "set" => format!("set{at} to {}", serde_json::to_string(&value_text(action.get("value").unwrap_or(&Value::Null))).unwrap_or_default()),
        "key" => {
            let mut parts: Vec<String> = action
                .get("modifiers")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(value_text).collect())
                .unwrap_or_default();
            parts.push(value_text(action.get("key").unwrap_or(&Value::Null)));
            format!("key {}{at}", parts.join("+"))
        }
        "scroll" => format!("scroll {}{at}", value_text(action.get("direction").unwrap_or(&Value::Null))),
        "menu" => {
            let path: Vec<String> = action
                .get("path")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(value_text).collect())
                .unwrap_or_default();
            format!("menu {}{at}", path.join(" > "))
        }
        "wait" => format!("wait {}ms", action.get("ms").map(value_text).unwrap_or_else(|| "0".to_owned())),
        other => format!("{}{at}", if other.is_empty() { "action" } else { other }),
    }
}

/// TS `instructionUpdateDiff`: a unified diff with two
/// lines of context, collapsing long unchanged runs.
pub fn instruction_update_diff(before: &str, after: &str) -> String {
    if before.trim().is_empty() {
        return after.to_owned();
    }
    let before_lines: Vec<&str> = before.split_inclusive('\n').collect();
    let after_lines: Vec<&str> = after.split_inclusive('\n').collect();
    let diff = shortest_edit(&before_lines, &after_lines);
    let Some(lines) = diff else {
        let mut out = String::new();
        for line in &before_lines {
            out.push_str(&format!("-{line}"));
            if !line.ends_with('\n') {
                out.push('\n');
            }
        }
        for line in &after_lines {
            out.push_str(&format!("+{line}"));
            if !line.ends_with('\n') {
                out.push('\n');
            }
        }
        return out;
    };
    const CONTEXT: usize = 2;
    let mut shown = vec![false; lines.len()];
    for (index, line) in lines.iter().enumerate() {
        if line.0 == ' ' {
            continue;
        }
        let from = index.saturating_sub(CONTEXT);
        let to = (index + CONTEXT).min(lines.len() - 1);
        for slot in shown.iter_mut().take(to + 1).skip(from) {
            *slot = true;
        }
    }
    let show_all = !shown.contains(&true);
    let mut out: Vec<String> = Vec::new();
    let mut hidden: Vec<String> = Vec::new();
    let flush = |hidden: &mut Vec<String>, out: &mut Vec<String>| {
        if hidden.len() > 1 {
            out.push(format!("… {} unchanged lines", hidden.len()));
        } else {
            out.append(hidden);
        }
    };
    for (index, (sign, text)) in lines.iter().enumerate() {
        let rendered = format!("{sign} {text}");
        if show_all || shown[index] {
            flush(&mut hidden, &mut out);
            out.push(rendered);
        } else {
            hidden.push(rendered);
        }
    }
    flush(&mut hidden, &mut out);
    out.join("\n")
}

fn same_line(a: &str, b: &str) -> bool {
    a == b && !a.contains(rakazo_core::secret_values::REDACTED_MARKER)
}

/// Shortest edit script (Myers), `None` past the cap.
fn shortest_edit(before: &[&str], after: &[&str]) -> Option<Vec<(char, String)>> {
    const MAX_CHANGED: usize = 500;
    let limit = (before.len() + after.len()).min(MAX_CHANGED);
    let offset = limit as i32 + 1;
    let size = 2 * limit + 3;
    let mut furthest = vec![0i32; size];
    let mut rounds: Vec<Vec<i32>> = Vec::new();
    let mut d = 0usize;
    'outer: loop {
        if d > limit {
            return None;
        }
        let mut k = -(d as i32);
        while k <= d as i32 {
            let idx = (offset + k) as usize;
            let mut x = if k == -(d as i32)
                || (k != d as i32 && furthest[idx - 1] < furthest[idx + 1])
            {
                furthest[idx + 1]
            } else {
                furthest[idx - 1] + 1
            };
            let mut y = x - k;
            while (x as usize) < before.len()
                && (y as usize) < after.len()
                && same_line(before[x as usize], after[y as usize])
            {
                x += 1;
                y += 1;
            }
            furthest[idx] = x;
            if (x as usize) >= before.len() && (y as usize) >= after.len() {
                rounds.push(furthest[(offset as usize - d)..=(offset as usize + d)].to_vec());
                break 'outer;
            }
            k += 2;
        }
        rounds.push(furthest[(offset as usize - d)..=(offset as usize + d)].to_vec());
        d += 1;
    }
    // Walk back.
    let mut reversed: Vec<(char, String)> = Vec::new();
    let mut x = before.len() as i32;
    let mut y = after.len() as i32;
    fn keep(
        before: &[&str],
        x: &mut i32,
        y: &mut i32,
        to_x: i32,
        to_y: i32,
        reversed: &mut Vec<(char, String)>,
    ) {
        while *x > to_x && *y > to_y {
            *x -= 1;
            *y -= 1;
            reversed.push((' ', before[*x as usize].to_owned()));
        }
    }
    for dd in (1..rounds.len()).rev() {
        let previous = |k: i32| -> i32 {
            rounds[dd - 1][(k + dd as i32 - 1) as usize]
        };
        let k = x - y;
        let added = k == -(dd as i32)
            || (k != dd as i32 && previous(k - 1) < previous(k + 1));
        let from_k = if added { k + 1 } else { k - 1 };
        let from_x = previous(from_k);
        let from_y = from_x - from_k;
        if added {
            keep(before, &mut x, &mut y, from_x, from_y + 1, &mut reversed);
            y -= 1;
            reversed.push(('+', after[y as usize].to_owned()));
        } else {
            keep(before, &mut x, &mut y, from_x + 1, from_y, &mut reversed);
            x -= 1;
            reversed.push(('-', before[x as usize].to_owned()));
        }
    }
    keep(before, &mut x, &mut y, 0, 0, &mut reversed);
    reversed.reverse();
    Some(reversed)
}
