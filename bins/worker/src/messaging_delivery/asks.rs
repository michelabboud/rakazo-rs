//! MSG-7 R8: how a pending request reads in a chat app
//! (TS `packages/core/src/asks/chat-app-asks.ts` and the
//! `extractText` options of messaging-delivery.ts). Pure
//! functions over opened message blocks.

use std::collections::HashSet;

use serde_json::Value;

use super::mirror::{PageLinkRenderer, page_links_as_titles};

/// TS `CHAT_APP_ASK_NOTE`.
pub const CHAT_APP_ASK_NOTE: &str = "(Answer in the app.)";
/// TS `CHAT_APP_TAKEOVER_NOTE`.
pub const CHAT_APP_TAKEOVER_NOTE: &str = "(Take over the screen in the app.)";

fn text_field<'a>(block: &'a Value, field: &str) -> Option<&'a str> {
    block.get(field).and_then(Value::as_str)
}

/// TS `chatAppAskText`: a still-pending question goes out as
/// its text, detail and numbered choices, then where to
/// answer it; any other request only its title and the note.
pub fn chat_app_ask_text(block: &Value, app_url: Option<&str>) -> Option<String> {
    if text_field(block, "kind") != Some("ask") || text_field(block, "status") == Some("answered") {
        return None;
    }
    let mut lines: Vec<String> = Vec::new();
    if rakazo_core::run_origin::is_question_ask_block(block) {
        if let Some(detail) = text_field(block, "detail")
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            lines.push(detail.to_owned());
        }
        if let Some(actions) = block.get("actions").and_then(Value::as_array) {
            for (index, action) in actions.iter().enumerate() {
                if let Some(label) = text_field(action, "label") {
                    lines.push(format!("{}. {label}", index + 1));
                }
            }
        }
    }
    let note = match app_url {
        Some(url) => format!("Answer in the app: {url}"),
        None => CHAT_APP_ASK_NOTE.to_owned(),
    };
    let mut parts: Vec<&str> = Vec::new();
    if let Some(text) = text_field(block, "text")
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        parts.push(text);
    }
    parts.extend(lines.iter().map(String::as_str));
    parts.push(&note);
    Some(parts.join("\n"))
}

/// TS `chatAppTakeoverText`: a pending screen takeover as
/// text plus where to do it. The pending state string is
/// `TAKEOVER_COMPUTER_PENDING_STATE` in TS.
pub fn chat_app_takeover_text(block: &Value) -> Option<String> {
    if text_field(block, "kind") != Some("computer") {
        return None;
    }
    // TS `TAKEOVER_COMPUTER_PENDING_STATE`.
    if text_field(block, "state") != Some("Needs you") {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    if let Some(text) = text_field(block, "text")
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        parts.push(text);
    }
    parts.push(CHAT_APP_TAKEOVER_NOTE);
    Some(parts.join("\n"))
}

/// TS `chatAppCardText`.
pub fn chat_app_card_text(app_url: Option<&str>) -> String {
    match app_url {
        Some(url) => format!("A connected app sent a card. Open it in the app: {url}"),
        None => "A connected app sent a card. (Open it in the app.)".to_owned(),
    }
}

/// TS `extractText` options the delivery paths use.
pub struct ExtractOptions<'a> {
    pub asks: bool,
    pub app_cards: bool,
    pub app_url: Option<&'a str>,
    pub page_link: Option<PageLinkRenderer<'a>>,
}

/// TS `extractText` over opened blocks: text with page links
/// titled, products as lines, optionally pending asks and
/// takeover requests as text, app cards as one line, and
/// unlinked page blocks as their link or title.
pub fn extract_text(
    blocks: &Value,
    linked_pages: &HashSet<String>,
    options: &ExtractOptions<'_>,
) -> String {
    extracted_parts(blocks, linked_pages, options)
}

/// The blocks `extract_text` would read from (TS `askBlocks`:
/// asks and takeover requests only).
pub fn ask_blocks(blocks: &Value) -> Vec<Value> {
    match blocks.as_array() {
        Some(items) => items
            .iter()
            .filter(|b| matches!(text_field(b, "kind"), Some("ask" | "computer")))
            .cloned()
            .collect(),
        None => Vec::new(),
    }
}

fn extracted_parts(
    blocks: &Value,
    linked_pages: &HashSet<String>,
    options: &ExtractOptions<'_>,
) -> String {
    let Some(blocks) = blocks.as_array() else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        match text_field(block, "kind") {
            Some("text") => {
                if let Some(text) = text_field(block, "text") {
                    parts.push(page_links_as_titles(text, options.page_link));
                }
            }
            Some("products") => parts.extend(
                rakazo_core::messages::product_text::product_text_lines(block),
            ),
            Some("ask") if options.asks => {
                if let Some(text) = chat_app_ask_text(block, options.app_url) {
                    parts.push(text);
                }
            }
            Some("app") if options.app_cards => {
                parts.push(chat_app_card_text(options.app_url));
            }
            Some("computer") if options.asks => {
                if let Some(text) = chat_app_takeover_text(block) {
                    parts.push(text);
                }
            }
            Some("page") => {
                let title = text_field(block, "title");
                let page_id = text_field(block, "pageId");
                if let (Some(title), Some(page_id)) = (title, page_id)
                    && !linked_pages.contains(page_id)
                {
                    parts.push(match options.page_link {
                        Some(render) => render(title, page_id),
                        None => title.to_owned(),
                    });
                }
            }
            _ => {}
        }
    }
    parts.join("\n").trim().to_owned()
}

/// TS `extractArtifactIds`: artifacts of image and file
/// blocks, in block order.
pub fn extract_artifact_ids(blocks: &Value) -> Vec<String> {
    match blocks.as_array() {
        Some(items) => items
            .iter()
            .filter(|b| matches!(text_field(b, "kind"), Some("image" | "file")))
            .filter_map(|b| text_field(b, "artifactId").map(str::to_owned))
            .collect(),
        None => Vec::new(),
    }
}

/// Whether any block is an answered ask (the group and
/// helper-result answered-question guards, R3/R10).
pub fn has_answered_ask(blocks: &Value) -> bool {
    match blocks.as_array() {
        Some(items) => items.iter().any(|b| {
            text_field(b, "kind") == Some("ask") && text_field(b, "status") == Some("answered")
        }),
        None => false,
    }
}
