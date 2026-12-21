//! The splitter proper (MSG-25 F1–F10): a line-by-line
//! port of TS `markdown-split.ts` `splitTree` and friends
//! over the `tree` nodes. Lengths are UTF-16 units.

use unicode_segmentation::UnicodeSegmentation;

use super::FormatPlatform;
use super::tree::{Kind, Node, parse_markdown, plain_text, utf16_len};
use super::writer::{WriteOptions, write_markdown};

const INLINE_PARENTS: &[&str] = &[
    "paragraph",
    "heading",
    "emphasis",
    "strong",
    "delete",
    "link",
    "tableCell",
];
const BLOCK_PARENTS: &[&str] = &["root", "blockquote", "listItem"];

struct Cut {
    head: Option<Node>,
    rest: Option<Node>,
}

struct NoFit;

/// Split `body` for `platform` (TS `splitMarkdown`):
/// blank vanishes, a fitting body goes whole byte-equal,
/// anything else is cut inside its blocks; a parse failure
/// or nesting past the bound splits the body as plain text.
pub fn split_markdown(body: &str, platform: FormatPlatform) -> Vec<String> {
    if body.trim().is_empty() {
        return Vec::new();
    }
    match parse_markdown(body) {
        Ok(raw) => {
            if fits_message(body, platform) {
                return vec![body.to_owned()];
            }
            let tree = inline_references(&raw);
            match split_tree(body, &tree, platform) {
                Ok(parts) => parts,
                Err(NoFit) => plain_fallback(body, platform),
            }
        }
        Err(_) => {
            tracing::warn!(
                chars = body.chars().count(),
                platform = platform.id(),
                "sending a whole reply as literal text: splitting its Markdown failed"
            );
            plain_fallback(body, platform)
        }
    }
}

fn plain_fallback(body: &str, platform: FormatPlatform) -> Vec<String> {
    let root = Node::with_children(Kind::Root, vec![Node::paragraph(vec![Node::text(body)])]);
    split_tree(body, &root, platform).unwrap_or_else(|_| grapheme_chunks(body, platform.limit()))
}

/// Last-resort cutting for a body no part of which fits
/// (unreachable at platform limits; keeps the reply moving).
fn grapheme_chunks(body: &str, limit: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut units = 0;
    for grapheme in body.graphemes(true) {
        let width = utf16_len(grapheme);
        if units + width > limit && !current.is_empty() {
            parts.push(std::mem::take(&mut current));
            units = 0;
        }
        current.push_str(grapheme);
        units += width;
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

fn fits_message(markdown: &str, platform: FormatPlatform) -> bool {
    let limit = platform.limit();
    utf16_len(markdown) <= limit
        && platform
            .sent_texts(markdown)
            .iter()
            .all(|text| platform.sent_measure(text) <= limit)
}

/// F3: every reference link or image becomes its inline
/// form using the collected definitions, definitions are
/// removed, footnote references become their marker text,
/// and footnote definitions a paragraph headed by the
/// marker. Unresolved references stay.
fn inline_references(root: &Node) -> Node {
    fn collect_definitions(
        node: &Node,
        map: &mut std::collections::HashMap<String, (String, Option<String>)>,
    ) {
        if let Kind::Definition {
            identifier,
            url,
            title,
            ..
        } = &node.kind
        {
            map.entry(identifier.clone())
                .or_insert_with(|| (url.clone(), title.clone()));
        }
        for child in &node.children {
            collect_definitions(child, map);
        }
    }
    let mut definitions: std::collections::HashMap<String, (String, Option<String>)> =
        std::collections::HashMap::new();
    collect_definitions(root, &mut definitions);
    fn marker(node: &Node) -> Node {
        let (identifier, label) = match &node.kind {
            Kind::FootnoteReference { identifier, label } => (identifier.clone(), label.clone()),
            Kind::FootnoteDefinition { identifier, label } => (identifier.clone(), label.clone()),
            _ => unreachable!(),
        };
        let name = label.unwrap_or(identifier);
        Node::text(format!("[^{name}]"))
    }

    fn transform(
        node: &Node,
        definitions: &std::collections::HashMap<String, (String, Option<String>)>,
    ) -> (Vec<Node>, bool) {
        match &node.kind {
            Kind::FootnoteReference { .. } => (vec![marker(node)], true),
            Kind::Definition { .. } => (Vec::new(), true),
            Kind::LinkReference { identifier, .. } => {
                let mut parts: Vec<Node> = Vec::new();
                let mut any_changed = false;
                for child in &node.children {
                    let (mut child_parts, changed) = transform(child, definitions);
                    any_changed |= changed;
                    parts.append(&mut child_parts);
                }
                match definitions.get(identifier) {
                    Some((url, title)) => {
                        let mut copy = node.clone();
                        copy.kind = Kind::Link {
                            url: url.clone(),
                            title: title.clone(),
                        };
                        copy.children = parts;
                        copy.from_source = false;
                        copy.range = None;
                        (vec![copy], true)
                    }
                    None if !any_changed => (vec![node.clone()], false),
                    None => {
                        let mut copy = node.clone();
                        copy.children = parts;
                        copy.from_source = false;
                        copy.range = None;
                        (vec![copy], true)
                    }
                }
            }
            Kind::ImageReference {
                identifier, alt, ..
            } => match definitions.get(identifier) {
                Some((url, title)) => {
                    let mut copy = node.clone();
                    copy.kind = Kind::Image {
                        url: url.clone(),
                        title: title.clone(),
                        alt: alt.clone(),
                    };
                    copy.children = Vec::new();
                    copy.from_source = false;
                    copy.range = None;
                    (vec![copy], true)
                }
                None => (vec![node.clone()], false),
            },
            Kind::FootnoteDefinition { .. } => {
                let mut blocks: Vec<Node> = Vec::new();
                let mut any_changed = false;
                for child in &node.children {
                    let (mut parts, changed) = transform(child, definitions);
                    any_changed |= changed;
                    for part in &mut parts {
                        part.from_source = false;
                        part.range = None;
                    }
                    blocks.append(&mut parts);
                }
                let _ = any_changed;
                let mut iter = blocks.into_iter();
                let first = iter.next();
                let rest: Vec<Node> = iter.collect();
                let mut out = Vec::new();
                match first {
                    Some(first) if first.type_name() == "paragraph" => {
                        let mut children = vec![marker(node), Node::text(": ")];
                        children.extend(first.children);
                        let mut head = Node::paragraph(children);
                        head.from_source = false;
                        out.push(head);
                        out.extend(rest);
                    }
                    Some(first) => {
                        out.push(Node::paragraph(vec![marker(node), Node::text(":")]));
                        out.push(first);
                        out.extend(rest);
                    }
                    None => {
                        out.push(Node::paragraph(vec![marker(node), Node::text(":")]));
                    }
                }
                (out, true)
            }
            _ if node.children.is_empty() => (vec![node.clone()], false),
            _ => {
                let mut out = Vec::new();
                let mut changed = false;
                for child in &node.children {
                    let (mut parts, child_changed) = transform(child, definitions);
                    changed |= child_changed;
                    out.append(&mut parts);
                }
                if !changed {
                    return (vec![node.clone()], false);
                }
                if out.is_empty() && node.type_name() != "root" {
                    return (Vec::new(), true);
                }
                let mut copy = node.clone();
                copy.children = out;
                copy.from_source = false;
                copy.range = None;
                (vec![copy], true)
            }
        }
    }

    let (mut parts, _) = transform(root, &definitions);
    if parts.is_empty() {
        root.clone()
    } else {
        parts.remove(0)
    }
}

fn text_length(node: &Node) -> usize {
    let own = node.value().map_or(0, utf16_len);
    own + node.children.iter().map(text_length).sum::<usize>()
}

/// A whole block keeps its source text; only a piece of
/// one is written out again.
fn serialize(source: &str, part: &Node) -> String {
    let default_opts = WriteOptions::default();
    part.children
        .iter()
        .map(|block| {
            if block.from_source
                && let Some((start, end)) = block.range
                && let Some(text) = source.get(start..end)
            {
                text.to_owned()
            } else {
                let root = Node::with_children(Kind::Root, vec![block.clone()]);
                write_markdown(&root, &default_opts).trim_end().to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn fits(source: &str, part: &Node, platform: FormatPlatform) -> bool {
    text_length(part) <= platform.limit() && fits_message(&serialize(source, part), platform)
}

/// `child` as the Markdown text it is written as, in place
/// of it under `parent` (the un-fittable fallback, F8).
fn literal(parent: &Node, child: &Node) -> Option<Node> {
    let inline = INLINE_PARENTS.contains(&parent.type_name());
    if child.type_name() == "text" || !(inline || BLOCK_PARENTS.contains(&parent.type_name())) {
        return None;
    }
    let default_opts = WriteOptions::default();
    let block = if inline {
        Node::paragraph(vec![child.clone()])
    } else {
        child.clone()
    };
    let root = Node::with_children(Kind::Root, vec![block]);
    let written = Node::text(write_markdown(&root, &default_opts).trim_end().to_owned());
    Some(if inline {
        written
    } else {
        Node::paragraph(vec![written])
    })
}

fn piece(node: &Node, items: Vec<Node>, first: usize) -> Node {
    let mut copy = node.clone();
    copy.children = items;
    copy.from_source = false;
    copy.range = None;
    if let Kind::List {
        ordered: true,
        start,
        ..
    } = &mut copy.kind
    {
        *start = Some(start.unwrap_or(1) + first as i64);
    }
    copy
}

type Lead<'a> = &'a dyn Fn(Option<Node>) -> Node;
type Alone<'a> = &'a dyn Fn(Node) -> Node;

fn take(
    source: &str,
    node: &Node,
    lead: Lead<'_>,
    alone: Alone<'_>,
    started: bool,
    platform: FormatPlatform,
) -> Cut {
    if !node.children.is_empty() {
        let children = &node.children;
        let mut guess = 0usize;
        let mut length = 0usize;
        while guess < children.len() {
            length += children[guess]
                .range
                .map_or(0, |(start, end)| end.saturating_sub(start));
            guess += 1;
            if length > platform.limit() {
                guess = guess.saturating_sub(1);
                break;
            }
        }
        if guess == 0 && !children.is_empty() {
            guess = 1;
        }
        let count = largest_fitting(children.len(), guess, |n| {
            fits(
                source,
                &lead(Some(piece(node, children[..n].to_vec(), 0))),
                platform,
            )
        });
        let Some(next) = children.get(count) else {
            return Cut {
                head: Some(node.clone()),
                rest: None,
            };
        };
        let leading: Vec<Node> = children[..count].to_vec();
        let here = |extra: Option<Node>| -> Option<Node> {
            if extra.is_some() || count > 0 {
                let mut items = leading.clone();
                if let Some(extra) = extra {
                    items.push(extra);
                }
                Some(piece(node, items, 0))
            } else {
                None
            }
        };
        let begun = started || count > 0;
        let ends_here = begun
            && (utf16_len(&serialize(source, &lead(here(None)))) >= platform.limit() / 2
                || fits(
                    source,
                    &alone(piece(node, vec![next.clone()], count)),
                    platform,
                ));
        let inside = |child: &Node| -> Cut {
            let lead_inner = |head: Option<Node>| -> Node { lead(here(head)) };
            let alone_inner = |rest: Node| -> Node { alone(piece(node, vec![rest], count)) };
            take(source, child, &lead_inner, &alone_inner, begun, platform)
        };
        let mut cut = if ends_here {
            Cut {
                head: None,
                rest: Some(next.clone()),
            }
        } else {
            inside(next)
        };
        if cut.head.is_none() && !begun {
            if let Some(as_text) = literal(node, next) {
                cut = inside(&as_text);
            }
            if cut.head.is_none() {
                return Cut {
                    head: None,
                    rest: Some(node.clone()),
                };
            }
        }
        let after: Vec<Node> = children[count + 1..].to_vec();
        let rest = if let Some(rest) = cut.rest.take() {
            let mut items = vec![rest];
            items.extend(after);
            Some(piece(node, items, count))
        } else if !after.is_empty() {
            Some(piece(node, after, count + 1))
        } else {
            None
        };
        return Cut {
            head: here(cut.head.take()),
            rest,
        };
    }
    let Some(value) = node.value() else {
        return Cut {
            head: None,
            rest: Some(node.clone()),
        };
    };
    let total = utf16_len(value);
    let max = largest_fitting(total.min(platform.limit()), platform.limit(), |n| {
        let mut head = node.clone();
        set_value(&mut head, prefix_utf16(value, n));
        head.from_source = false;
        head.range = None;
        fits(source, &lead(Some(head)), platform)
    });
    if max == total {
        return Cut {
            head: Some(node.clone()),
            rest: None,
        };
    }
    let code = node.type_name() == "code";
    let end = if max > 0 {
        let found = break_before(value, max, code);
        if found > 0 {
            found
        } else if started {
            0
        } else {
            max
        }
    } else if started {
        0
    } else {
        max
    };
    if end == 0 {
        return Cut {
            head: None,
            rest: Some(node.clone()),
        };
    }
    let resume = if code && char_at_utf16(value, end) == Some('\n') {
        end + 1
    } else {
        end
    };
    let mut head = node.clone();
    set_value(&mut head, prefix_utf16(value, end));
    head.from_source = false;
    head.range = None;
    let rest = if resume < total {
        let mut rest = node.clone();
        set_value(&mut rest, suffix_utf16(value, resume));
        rest.from_source = false;
        rest.range = None;
        Some(rest)
    } else {
        None
    };
    Cut {
        head: Some(head),
        rest,
    }
}

fn set_value(node: &mut Node, value: String) {
    match &mut node.kind {
        Kind::Text { value: slot }
        | Kind::Code { value: slot, .. }
        | Kind::InlineCode { value: slot }
        | Kind::Html { value: slot } => *slot = value,
        _ => {}
    }
}

/// The longest prefix within `units` UTF-16 units (never
/// splitting a character; TS slices may split a surrogate
/// pair, which Rust strings cannot hold).
fn prefix_utf16(value: &str, units: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for ch in value.chars() {
        let width = utf16_len(&ch.to_string());
        if used + width > units {
            break;
        }
        out.push(ch);
        used += width;
    }
    out
}

fn suffix_utf16(value: &str, units: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for ch in value.chars() {
        let width = utf16_len(&ch.to_string());
        if used >= units {
            out.push(ch);
        }
        used += width;
    }
    out
}

fn char_at_utf16(value: &str, units: usize) -> Option<char> {
    let mut used = 0;
    for ch in value.chars() {
        if used == units {
            return Some(ch);
        }
        used += utf16_len(&ch.to_string());
        if used > units {
            return None;
        }
    }
    None
}

/// The most leading items that fit, trying `guess` first.
fn largest_fitting(max: usize, guess: usize, fits: impl Fn(usize) -> bool) -> usize {
    if max < 1 {
        return 0;
    }
    let mut low = 0usize;
    let mut high = guess.clamp(1, max);
    while high <= max && fits(high) {
        low = high;
        high = if high == max {
            max + 1
        } else {
            (high * 2).min(max)
        };
    }
    while high - low > 1 {
        let middle = (low + high) / 2;
        if fits(middle) {
            low = middle;
        } else {
            high = middle;
        }
    }
    low
}

/// Where to end a piece that fits up to `max` UTF-16
/// units: a line break in the second half, else a space
/// there, else the last whole grapheme. Code breaks only
/// between lines while it has any.
fn break_before(value: &str, max: usize, code: bool) -> usize {
    let least = if code {
        1.0
    } else {
        (max as f64 / 2.0).max(1.0)
    };
    // Last `\n` at or before `max` (UTF-16 index).
    let mut line: Option<usize> = None;
    let mut used = 0;
    for ch in value.chars() {
        if used > max {
            break;
        }
        if ch == '\n' {
            line = Some(used);
        }
        used += utf16_len(&ch.to_string());
    }
    if let Some(line) = line
        && (line as f64) >= least
    {
        return line;
    }
    if !code {
        // `slice(0, max + 1)` whitespace followed only by
        // non-whitespace to its end.
        let prefix = prefix_utf16(value, max + 1);
        let trailing_non_ws = prefix
            .chars()
            .rev()
            .take_while(|c| !c.is_whitespace())
            .map(|c| utf16_len(&c.to_string()))
            .sum::<usize>();
        let prefix_units = utf16_len(&prefix);
        if prefix_units > trailing_non_ws {
            let space_at = prefix_units - trailing_non_ws - 1;
            if let Some(ch) = char_at_utf16(&prefix, space_at)
                && ch.is_whitespace()
                && (space_at as f64) >= least
            {
                return space_at;
            }
        }
    }
    // The grapheme containing index `max`, at its start.
    let mut used = 0;
    for grapheme in value.graphemes(true) {
        let width = utf16_len(grapheme);
        if max < used + width {
            return used;
        }
        used += width;
    }
    max
}

/// Drops the white space and line breaks a cut leaves at
/// the end (or start) of a part.
fn trim_edge(node: &Node, end: bool) -> Option<Node> {
    if node.type_name() == "break" {
        return None;
    }
    if node.type_name() == "text" {
        let value = node.value().unwrap_or_default();
        let trimmed = if end {
            value.trim_end()
        } else {
            value.trim_start()
        };
        if trimmed == value {
            return Some(node.clone());
        }
        if trimmed.is_empty() {
            return None;
        }
        let mut copy = node.clone();
        set_value(&mut copy, trimmed.to_owned());
        copy.from_source = false;
        copy.range = None;
        return Some(copy);
    }
    if node.children.is_empty() {
        return Some(node.clone());
    }
    let original_len = node.children.len();
    let mut children = node.children.clone();
    loop {
        if children.is_empty() {
            break;
        }
        let index = if end { children.len() - 1 } else { 0 };
        let child = children[index].clone();
        match trim_edge(&child, end) {
            Some(trimmed) => {
                let unchanged = trimmed == child;
                children[index] = trimmed;
                if unchanged && children.len() == original_len {
                    return Some(node.clone());
                }
                let mut copy = node.clone();
                copy.children = children;
                copy.from_source = false;
                copy.range = None;
                return Some(copy);
            }
            None => {
                children.remove(index);
            }
        }
    }
    if node.type_name() == "root" {
        let mut copy = node.clone();
        copy.children = children;
        copy.from_source = false;
        copy.range = None;
        Some(copy)
    } else {
        None
    }
}

fn split_tree(source: &str, root: &Node, platform: FormatPlatform) -> Result<Vec<String>, NoFit> {
    let mut parts: Vec<String> = Vec::new();
    let mut rest: Option<Node> = Some(root.clone());
    while let Some(current) = rest {
        let (head, next_rest) = if fits(source, &current, platform) {
            (Some(current.clone()), None)
        } else {
            let lead = |piece: Option<Node>| -> Node {
                piece.unwrap_or_else(|| Node::with_children(Kind::Root, Vec::new()))
            };
            let alone = |piece: Node| piece;
            let cut = take(source, &current, &lead, &alone, false, platform);
            (cut.head, cut.rest)
        };
        let Some(head) = head else {
            return Err(NoFit);
        };
        let head = trim_edge(&head, true);
        let next_rest = next_rest.and_then(|rest| trim_edge(&rest, false));
        rest = next_rest;
        let Some(head) = head else {
            continue;
        };
        let part = serialize(source, &head);
        if !plain_text(&head).trim().is_empty()
            && platform
                .sent_texts(&part)
                .iter()
                .all(|text| !text.trim().is_empty())
        {
            parts.push(part);
        }
    }
    Ok(parts)
}
