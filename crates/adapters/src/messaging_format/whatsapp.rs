//! WhatsApp rendering (MSG-25 F17): the SDK converter's
//! AST transforms (headings to bold paragraphs, rules to
//! `━━━`, tables to ASCII code) over the shared writer
//! with WhatsApp's inline handlers.

use super::EmojiPlatform;
use super::tree::{Kind, Node, parse_markdown, table_to_ascii};
use super::writer::{WriteOptions, write_markdown};

fn transform(node: &Node) -> Node {
    match &node.kind {
        Kind::Heading { .. } => {
            let mut flat: Vec<Node> = Vec::new();
            for child in &node.children {
                if matches!(child.kind, Kind::Strong) {
                    flat.extend(child.children.iter().map(transform));
                } else {
                    flat.push(transform(child));
                }
            }
            Node::paragraph(vec![Node::with_children(Kind::Strong, flat)])
        }
        Kind::ThematicBreak => Node::paragraph(vec![Node::text("\u{2501}\u{2501}\u{2501}")]),
        Kind::Table { .. } => Node::with_children(
            Kind::Code {
                lang: None,
                meta: None,
                value: table_to_ascii(node),
            },
            Vec::new(),
        ),
        _ => {
            let mut out = node.clone();
            out.children = node.children.iter().map(transform).collect();
            out
        }
    }
}

fn whatsapp_options() -> WriteOptions {
    WriteOptions {
        emphasis: '_',
        bullet: '-',
        whatsapp: true,
        ..WriteOptions::default()
    }
}

/// The sent text for a parsed part (`fromAst`, trimmed,
/// emoji placeholders converted for WhatsApp).
pub fn whatsapp_payloads(node: &Node) -> Vec<String> {
    let rendered = write_markdown(&transform(node), &whatsapp_options());
    vec![super::convert_emoji_placeholders(
        rendered.trim(),
        EmojiPlatform::Gchat,
    )]
}

/// The send text for a serialized part, measured the way
/// TS measures it: parse the part markdown, render.
pub fn whatsapp_payloads_markdown(markdown: &str) -> Vec<String> {
    match parse_markdown(markdown) {
        Ok(node) => whatsapp_payloads(&node),
        Err(_) => vec![markdown.to_owned()],
    }
}

/// The send text for a markdown part (the sender's path).
pub fn whatsapp_formatted(markdown: &str) -> String {
    match parse_markdown(markdown) {
        Ok(node) => whatsapp_payloads(&node)
            .into_iter()
            .next()
            .unwrap_or_else(|| markdown.to_owned()),
        Err(_) => markdown.to_owned(),
    }
}
