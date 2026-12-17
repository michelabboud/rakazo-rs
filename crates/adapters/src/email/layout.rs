//! The one HTML layout every product mail shares (ACC-21
//! Y1-Y6), with the plain-text body built from the same
//! blocks. TS source: `packages/auth/src/email.tsx`
//! (`message`, `Button`, `Code`, `FinePrint`, `withNodes`)
//! and `packages/ui-tokens` web tokens.

use crate::mailer::TransactionalEmail;

use super::locale::{text_direction, translate};

/// A piece of a paragraph: plain text, or a link standing
/// where its sentence has `{key}`.
#[derive(Debug, Clone)]
pub enum Inline {
    Text(String),
    Link { text: String, href: String },
}

/// The blocks a mail is built from (Y6: both renderings come
/// from these, never one from the other).
#[derive(Debug, Clone)]
pub enum Block {
    /// A paragraph.
    Text(Vec<Inline>),
    /// A step title (`<strong>1. …</strong>` rows).
    Strong(Vec<Inline>),
    /// A paragraph set off by 28px above (the welcome closing).
    Closing(Vec<Inline>),
    /// The one action button.
    Button { label: String, href: String },
    /// Small print (expiry notes, ignore-lines).
    FinePrint(Vec<Inline>),
    /// A code in large spaced letters.
    Code(String),
}

/// The header picture, where a template names one (Y3).
#[derive(Debug, Clone, Copy)]
pub struct Image<'a> {
    pub src: &'a str,
    pub alt: &'a str,
}

fn escape_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_attr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn inline_html(inline: &Inline) -> String {
    match inline {
        Inline::Text(text) => escape_text(text),
        Inline::Link { text, href } => format!(
            "<a href=\"{}\" style=\"color:#1C1C1C;text-decoration:underline\">{}</a>",
            escape_attr(href),
            escape_text(text)
        ),
    }
}

fn block_html(block: &Block) -> String {
    let inlines = |items: &[Inline]| items.iter().map(inline_html).collect::<String>();
    match block {
        Block::Text(items) => format!(
            "<p style=\"font-size:14px;line-height:24px;margin:16px 0\">{}</p>",
            inlines(items)
        ),
        Block::Strong(items) => format!(
            "<p style=\"font-size:14px;line-height:24px;margin:20px 0 4px\"><strong>{}</strong></p>",
            inlines(items)
        ),
        Block::Closing(items) => format!(
            "<p style=\"font-size:14px;line-height:24px;margin:28px 0 16px\">{}</p>",
            inlines(items)
        ),
        Block::Button { label, href } => format!(
            "<div style=\"margin:24px 0\"><a href=\"{}\" class=\"email-button\" style=\"background-color:#1C1C1C;color:#FCFCFC;border-radius:8px;padding:11px 20px;font-size:15px;font-weight:600;text-decoration:none;display:inline-block\">{}</a></div>",
            escape_attr(href),
            escape_text(label)
        ),
        Block::FinePrint(items) => format!(
            "<p class=\"email-muted\" style=\"color:#1C1C1CAD;font-size:13px;margin-bottom:0\">{}</p>",
            inlines(items)
        ),
        Block::Code(code) => format!(
            "<p style=\"font-family:ui-monospace, Menlo, Consolas, monospace;font-size:28px;font-weight:600;letter-spacing:6px;margin:16px 0\">{}</p>",
            escape_text(code)
        ),
    }
}

fn inline_text(inline: &Inline) -> String {
    match inline {
        Inline::Text(text) => text.clone(),
        Inline::Link { text, href } => {
            if text == href {
                href.clone()
            } else {
                format!("{text} {href}")
            }
        }
    }
}

fn block_text(block: &Block) -> String {
    let inlines = |items: &[Inline]| {
        items
            .iter()
            .map(inline_text)
            .collect::<Vec<String>>()
            .join("")
    };
    match block {
        Block::Text(items) | Block::Strong(items) | Block::Closing(items) => inlines(items),
        Block::Button { label, href } => {
            if label == href {
                href.clone()
            } else {
                format!("{label} {href}")
            }
        }
        Block::FinePrint(items) => inlines(items),
        Block::Code(code) => code.clone(),
    }
}

/// Places each `{key}` of a translated sentence as its node
/// (Y5, TS `withNodes`): text and nodes alternate where the
/// sentence puts them; a key without a node renders nothing.
pub fn fill(template: &str, nodes: &[(&str, Vec<Inline>)]) -> Vec<Inline> {
    let mut out: Vec<Inline> = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            break;
        };
        let key = &after[..close];
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            out.push(Inline::Text(rest[..=open].to_string()));
            rest = after;
            continue;
        }
        if open > 0 {
            out.push(Inline::Text(rest[..open].to_string()));
        }
        if let Some((_, node)) = nodes.iter().find(|(name, _)| *name == key) {
            out.extend(node.iter().cloned());
        }
        rest = &after[close + 1..];
    }
    if !rest.is_empty() {
        out.push(Inline::Text(rest.to_string()));
    }
    out
}

/// Render one mail (Y1-Y6): the HTML page and the plain text
/// from the same blocks; `unsubscribe` adds the one-click
/// footer line and headers (Y4).
pub fn render(
    to: &str,
    locale: &str,
    subject: &str,
    blocks: &[Block],
    unsubscribe: Option<&str>,
    image: Option<Image<'_>>,
) -> TransactionalEmail {
    let dir = text_direction(locale);
    let content_html: String = blocks.iter().map(block_html).collect();
    let unsubscribe_html = unsubscribe.map_or_else(String::new, |url| {
        format!(
            "<hr style=\"border-color:#1C1C1C1F;margin-top:28px\"/><p class=\"email-muted\" style=\"color:#1C1C1CAD;font-size:13px;margin-bottom:0\"><a href=\"{}\" style=\"color:#1C1C1CAD\">{}</a></p>",
            escape_attr(url),
            escape_text(&translate(locale, "Unsubscribe", &[]))
        )
    });
    let top_html = match image {
        Some(image) => format!(
            "<img src=\"{}\" alt=\"{}\" width=\"520\" style=\"width:100%;height:auto;display:block\"/>",
            escape_attr(image.src),
            escape_attr(image.alt)
        ),
        None => String::new(),
    };
    let wordmark_html = if image.is_some() {
        String::new()
    } else {
        "<p style=\"margin:0 0 24px;font-size:22px;font-weight:600;letter-spacing:-0.5px\">rakazo</p>"
            .to_string()
    };
    let html = format!(
        "<!doctype html><html lang=\"{}\" dir=\"{}\"><head><meta charset=\"utf-8\"/><meta name=\"color-scheme\" content=\"light dark\"/><meta name=\"supported-color-schemes\" content=\"light dark\"/><style>@media (prefers-color-scheme: dark){{.email-body,.email-body div{{background-color:#0A0A0A !important}}.email-card{{background-color:#161616 !important;color:#F5F5F5 !important;border-color:#F5F5F51A !important}}.email-card p,.email-card a{{color:#F5F5F5 !important}}.email-card p.email-muted,.email-card p.email-muted a{{color:#F5F5F5A8 !important}}.email-card a.email-button{{background-color:#F5F5F5 !important;color:#121212 !important}}}}</style></head><body class=\"email-body\" style=\"background-color:#F2F2F2;color:#1C1C1C;font-family:Arial, Helvetica, sans-serif;margin:0;padding:32px 12px\"><div class=\"email-card\" style=\"max-width:520px;background-color:#FFFFFF;color:#1C1C1C;border-radius:12px;border:1px solid #1C1C1C1F;overflow:hidden;margin:0 auto\">{top_html}<div style=\"padding:24px 32px\">{wordmark_html}{content_html}{unsubscribe_html}</div></div></body></html>",
        escape_attr(locale),
        dir,
    );
    let mut text_blocks: Vec<String> = Vec::new();
    if image.is_none() {
        text_blocks.push("rakazo".to_string());
    }
    text_blocks.extend(blocks.iter().map(block_text));
    if let Some(url) = unsubscribe {
        text_blocks.push(format!("{} {url}", translate(locale, "Unsubscribe", &[])));
    }
    let text = format!("{}\n", text_blocks.join("\n\n"));
    let mut mail = TransactionalEmail::new(to, subject, text);
    mail.html = Some(html);
    if let Some(url) = unsubscribe {
        mail.headers
            .insert("List-Unsubscribe".to_string(), format!("<{url}>"));
        mail.headers.insert(
            "List-Unsubscribe-Post".to_string(),
            "List-Unsubscribe=One-Click".to_string(),
        );
    }
    mail
}
