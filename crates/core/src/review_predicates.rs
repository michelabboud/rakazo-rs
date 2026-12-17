//! Review predicates (TOOL-36 P16–P18): the lasting-write
//! kinds and data-exfiltration checks an Auto review reads,
//! and the payment-receipt filter. TS `action-approval.ts`
//! (`lastingWriteKind`, `savedContextWriteNeedsReview`,
//! `ownComputerActionNeedsReview`, `clicksBeforeTyping`,
//! `receiptItems`); the gate's async checks arrive as plain
//! booleans here.

use serde_json::{Map, Value};

/// Whether an argument counts as given: providers send
/// omitted optional fields as null or blank; only anything
/// else counts.
pub fn argument_given(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(_) => true,
    }
}

fn text_edits_given(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Array(items)) => !items.is_empty(),
        other => argument_given(other),
    }
}

/// Whether a routine update writes its prompt: a whole new
/// one, or edits to the stored one.
pub fn writes_routine_prompt(args: &Map<String, Value>) -> bool {
    argument_given(args.get("prompt")) || text_edits_given(args.get("promptEdits"))
}

/// The write that outlives the run an Auto review is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastingWrite {
    Memory,
    Routine,
    Instructions,
}

/// The lasting write of this call, if any. A routine update
/// writes its words only when it changes its prompt or
/// events; a pause or a new time does not. A child bot's
/// instructions always ask its owner, unreviewed.
pub fn lasting_write_kind(
    tool_name: &str,
    args: &Map<String, Value>,
    new_site: bool,
    saved_context_write: bool,
    own_computer_action: bool,
) -> Option<LastingWrite> {
    if new_site || own_computer_action {
        return None;
    }
    if saved_context_write {
        return Some(LastingWrite::Memory);
    }
    if tool_name == "schedule_create" || tool_name == "create_child_routine" {
        return Some(LastingWrite::Routine);
    }
    if tool_name == "schedule_update"
        && (writes_routine_prompt(args) || argument_given(args.get("on")))
    {
        return Some(LastingWrite::Routine);
    }
    // A blank value leaves the instructions as they are, and
    // a paged read (an offset) only returns the settings.
    if tool_name == "update_bot"
        && argument_given(args.get("instructions"))
        && !argument_given(args.get("instructions_offset").or_else(|| args.get("instructionsOffset")))
    {
        return Some(LastingWrite::Instructions);
    }
    None
}

const MEMORY_WRITE_TOOLS: [&str; 3] = ["remember", "save_memory", "suggest_team_learning"];
const SKILL_WRITE_TOOLS: [&str; 2] = ["skill_create", "skill_update"];

/// A memory or skill save is checked by the approval model
/// in Auto once outside text entered the run: saved text
/// outlives the run, so text written there would steer
/// every later run.
pub fn saved_context_write_needs_review(tool_name: &str, tainted: bool) -> bool {
    (MEMORY_WRITE_TOOLS.contains(&tool_name) || SKILL_WRITE_TOOLS.contains(&tool_name)) && tainted
}

fn actions_of(args: &Map<String, Value>) -> Vec<&Map<String, Value>> {
    match args.get("actions") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_object)
            .collect(),
        _ => Vec::new(),
    }
}

/// What a call could send, and where it goes: `"page"` when
/// it goes to a page's site, `"other"` anywhere else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sends {
    Page,
    Other,
}

fn what_could_send(tool_name: &str, args: &Map<String, Value>) -> Option<Sends> {
    match tool_name {
        // A shell command can reach anything.
        "shell" => Some(Sends::Other),
        "browser_navigate" => Some(Sends::Page),
        "open_path" => {
            // Only an http(s) link opens as a page; anything
            // else is a workspace file.
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            starts_with_http_link(path).then_some(Sends::Page)
        }
        "browser_act" => actions_of(args)
            .iter()
            .any(|action| {
                matches!(
                    action.get("kind").and_then(Value::as_str),
                    Some("fill" | "type" | "upload")
                )
            })
            .then_some(Sends::Page),
        "computer_act" => actions_of(args)
            .iter()
            .any(|action| {
                matches!(action.get("kind").and_then(Value::as_str), Some("type" | "key"))
                    || action
                        .get("uri")
                        .and_then(Value::as_str)
                        .is_some_and(|uri| !uri.trim().is_empty())
            })
            .then_some(Sends::Other),
        "launch_app" => args
            .get("uri")
            .and_then(Value::as_str)
            .is_some_and(|uri| !uri.trim().is_empty())
            .then_some(Sends::Other),
        "show_products" => (!product_links(args).is_empty()).then_some(Sends::Other),
        _ => None,
    }
}

fn starts_with_http_link(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// The addresses a show_products call writes into its
/// photos and links, as the tool accepts them: https URLs
/// with no userinfo (TS `cloudAgentHttpsUrl`).
pub fn product_links(args: &Map<String, Value>) -> Vec<String> {
    let mut links = Vec::new();
    if let Some(Value::Array(items)) = args.get("items") {
        for item in items {
            let Some(item) = item.as_object() else { continue };
            let mut push = |value: Option<&Value>| {
                if let Some(text) = value.and_then(Value::as_str)
                    && is_cloud_https_url(text)
                {
                    links.push(text.to_owned());
                }
            };
            push(item.get("href"));
            if let Some(Value::Array(images)) = item.get("images") {
                for image in images {
                    push(Some(image));
                }
            }
        }
    }
    links
}

fn is_cloud_https_url(text: &str) -> bool {
    match url::Url::parse(text) {
        Ok(url) => {
            url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
        }
        Err(_) => false,
    }
}

/// Whether a call on the bot's own computer could send
/// something off it, and so goes to the approval model in
/// Auto once outside text entered the run. Page clicks,
/// pointer moves, scrolling and opening a file or app send
/// nothing the bot chose.
pub fn own_computer_action_needs_review(
    tool_name: &str,
    args: &Map<String, Value>,
    tainted: bool,
    page_site_given: bool,
) -> bool {
    let Some(sends) = what_could_send(tool_name, args) else {
        return false;
    };
    if !tainted {
        return false;
    }
    sends != Sends::Page || !page_site_given
}

/// A click before what a page action types can leave the
/// page, so the typing lands on another.
pub fn clicks_before_typing(args: &Map<String, Value>) -> bool {
    let kinds: Vec<&str> = actions_of(args)
        .iter()
        .map(|action| action.get("kind").and_then(Value::as_str).unwrap_or_default())
        .collect();
    let Some(first_click) = kinds.iter().position(|kind| *kind == "click") else {
        return false;
    };
    kinds[first_click + 1..]
        .iter()
        .any(|kind| matches!(*kind, "fill" | "type" | "upload"))
}

/// A payment receipt's page lines, leaving out any the page
/// named like one of the card's own rows (the labels, as the
/// app words them), so merchant text never reads as the
/// card's.
pub fn receipt_items<'a>(items: &[&'a str], labels: &[&str]) -> Vec<&'a str> {
    let own: Vec<String> = labels
        .iter()
        .map(|label| label.trim().to_lowercase())
        .filter(|label| !label.is_empty())
        .collect();
    items
        .iter()
        .copied()
        .filter(|item| {
            let name = item.trim().to_lowercase();
            !own.iter().any(|label| {
                // "Total" and "Total due" pose as the card's
                // row; "Totally Oats" doesn't.
                name.starts_with(label.as_str())
                    && !name[label.len()..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphanumeric())
            })
        })
        .collect()
}
