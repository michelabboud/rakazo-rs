//! Telegram renderings (MSG-25 F14–F16): the MarkdownV2
//! renderer of `@chat-adapter/telegram@4.44.0`
//! (`TelegramFormatConverter.fromAst` + `renderMarkdownV2`)
//! and rakazo's plain fallback (`telegramFallbackText`).

use super::EmojiPlatform;
use super::tree::{Kind, Node, parse_markdown, plain_text, table_to_ascii};

const MDV2_SPECIALS: &[char] = &[
    '_', '*', '[', ']', '(', ')', '~', '`', '>', '#', '+', '-', '=', '|', '{', '}', '.', '!', '\\',
];

fn escape_md_v2(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if MDV2_SPECIALS.contains(&ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn escape_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '`' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn escape_link_url(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch == ')' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Replace every table with its ASCII code block (the
/// converter's `walkAst` preprocessing).
fn tables_to_code(node: &Node) -> Node {
    if node.type_name() == "table" {
        return Node::with_children(
            Kind::Code {
                lang: None,
                meta: None,
                value: table_to_ascii(node),
            },
            Vec::new(),
        );
    }
    let mut out = node.clone();
    out.children = node.children.iter().map(tables_to_code).collect();
    out
}

fn render(node: &Node) -> String {
    let join = |children: &[Node], sep: &str| -> String {
        children.iter().map(render).collect::<Vec<_>>().join(sep)
    };
    match &node.kind {
        Kind::Root => join(&node.children, "\n\n"),
        Kind::Paragraph => join(&node.children, ""),
        Kind::Text { value } => escape_md_v2(value),
        Kind::Strong => format!("*{}*", join(&node.children, "")),
        Kind::Emphasis => format!("_{}_", join(&node.children, "")),
        Kind::Delete => format!("~{}~", join(&node.children, "")),
        Kind::InlineCode { value } => format!("`{}`", escape_code(value)),
        Kind::Code { lang, value, .. } => {
            format!(
                "```{}\n{}\n```",
                lang.as_deref().unwrap_or(""),
                escape_code(value)
            )
        }
        Kind::Link { url, .. } => {
            format!("[{}]({})", join(&node.children, ""), escape_link_url(url))
        }
        Kind::Blockquote => {
            let inner = join(&node.children, "\n");
            inner
                .lines()
                .map(|line| format!(">{line}"))
                .collect::<Vec<_>>()
                .join("\n")
        }
        Kind::List { ordered, start, .. } => node
            .children
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let content = join(&item.children, "\n");
                if *ordered {
                    let number = start.unwrap_or(1) + index as i64;
                    format!("{} {content}", escape_md_v2(&format!("{number}.")))
                } else {
                    format!("\\- {content}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Kind::ListItem { .. } => join(&node.children, "\n"),
        Kind::Heading { .. } => format!("*{}*", join(&node.children, "")),
        Kind::ThematicBreak => escape_md_v2("\u{2014}\u{2014}\u{2014}"),
        Kind::Break => "\n".to_owned(),
        Kind::Image { url, alt, .. } => {
            format!("[{}]({})", escape_md_v2(alt), escape_link_url(url))
        }
        Kind::Html { value } => escape_md_v2(value),
        Kind::FootnoteReference { identifier, label } => {
            let name = label
                .as_ref()
                .filter(|label| !label.is_empty())
                .unwrap_or(identifier);
            escape_md_v2(&format!("[^{name}]"))
        }
        Kind::FootnoteDefinition { .. } => String::new(),
        Kind::Definition { .. } => String::new(),
        Kind::LinkReference { .. } => join(&node.children, ""),
        Kind::ImageReference {
            identifier, label, ..
        } => {
            let name = label
                .as_ref()
                .filter(|label| !label.is_empty())
                .unwrap_or(identifier);
            escape_md_v2(name)
        }
        // Tables were rewritten to code blocks above; the
        // SDK throws here, the splitter must not.
        Kind::Table { .. } | Kind::TableRow | Kind::TableCell => String::new(),
    }
}

/// `TelegramFormatConverter.fromAst`: tables to code, then
/// MarkdownV2, trimmed.
pub fn render_markdown_v2(node: &Node) -> String {
    render(&tables_to_code(node)).trim().to_owned()
}

fn fallback_walk(node: &Node) -> Node {
    let replaced = match &node.kind {
        Kind::Link { url, .. } => {
            let label = plain_text(&Node::paragraph(node.children.clone()));
            Some(fallback_text_node(url, &label))
        }
        Kind::Image { url, alt, .. } => Some(fallback_text_node(url, alt)),
        _ => None,
    };
    if let Some(text) = replaced {
        return text;
    }
    let mut out = node.clone();
    out.children = node.children.iter().map(fallback_walk).collect();
    out
}

fn fallback_text_node(url: &str, label: &str) -> Node {
    if label.is_empty() {
        return Node::text(url.to_owned());
    }
    let bare = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("mailto:"))
        .unwrap_or(url);
    let bare_no_slash = bare.strip_suffix('/').unwrap_or(bare);
    if label == url || label == bare || label == bare_no_slash {
        Node::text(label.to_owned())
    } else {
        Node::text(format!("{label} ({url})"))
    }
}

/// `telegramFallbackText` on an already-parsed tree: the
/// plain rendering, or `markdown` itself when nothing is
/// left of it.
pub fn fallback_text(node: &Node, markdown: &str) -> String {
    let plain = plain_text(&fallback_walk(node));
    if plain.trim().is_empty() {
        markdown.to_owned()
    } else {
        plain
    }
}

/// Both texts a part may be sent as (MarkdownV2 first, the
/// plain fallback second), emoji placeholders converted.
pub fn telegram_payloads(node: &Node, markdown: &str) -> Vec<String> {
    vec![
        super::convert_emoji_placeholders(&render_markdown_v2(node), EmojiPlatform::Gchat),
        super::convert_emoji_placeholders(&fallback_text(node, markdown), EmojiPlatform::Gchat),
    ]
}

/// Both send texts for a serialized part, measured the
/// way TS measures them: parse the part markdown, render.
/// A part that no longer parses inside the depth bound
/// counts as its own plain text.
pub fn telegram_payloads_markdown(markdown: &str) -> Vec<String> {
    match parse_markdown(markdown) {
        Ok(node) => telegram_payloads(&node, markdown),
        Err(_) => vec![markdown.to_owned()],
    }
}

/// The formatted send text for one part, or `None` when it
/// cannot be parsed inside the depth bound (send plain).
pub fn telegram_formatted(markdown: &str) -> Option<String> {
    let node = parse_markdown(markdown).ok()?;
    Some(super::convert_emoji_placeholders(
        &render_markdown_v2(&node),
        EmojiPlatform::Gchat,
    ))
}

/// The plain send text for one part (the `can't parse
/// entities` retry).
pub fn telegram_plain(markdown: &str) -> String {
    match parse_markdown(markdown) {
        Ok(node) => {
            super::convert_emoji_placeholders(&fallback_text(&node, markdown), EmojiPlatform::Gchat)
        }
        Err(_) => markdown.to_owned(),
    }
}

/// Telegram's MarkdownV2 rejection (`TELEGRAM_MARKDOWN_PARSE_ERROR_PATTERN`).
pub fn is_markdown_parse_error(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    lower.contains("can't parse entities") || lower.contains("can't parse caption entities")
}
