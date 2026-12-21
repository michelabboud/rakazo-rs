//! The markdown writer: a port of `mdast-util-to-markdown`
//! defaults plus the GFM table/strikethrough/footnote
//! handlers (the MSG-25 tree writer; split out of `tree.rs`
//! at the line cap).

use super::safe::{
    UNSAFE_PATTERNS, contains_exact_backtick_run, encode_character_reference, escape_pipes_in_code,
    pattern_in_scope, replace_at_break_newlines, whatsapp_text,
};
use super::tree::{Kind, Node, indent_lines, markdown_table, to_string, utf16_len};

/// Writer settings (mdast-util-to-markdown defaults;
/// WhatsApp overrides the inline handlers and markers).
#[derive(Clone, Debug)]
pub struct WriteOptions {
    pub emphasis: char,
    pub strong: char,
    pub bullet: char,
    pub bullet_ordered: char,
    pub rule: char,
    pub quote: char,
    pub fence: char,
    pub whatsapp: bool,
}

impl Default for WriteOptions {
    fn default() -> Self {
        WriteOptions {
            emphasis: '*',
            strong: '*',
            bullet: '*',
            bullet_ordered: '.',
            rule: '*',
            quote: '"',
            fence: '`',
            whatsapp: false,
        }
    }
}

/// Serialize a root (or a single phrasing node wrapped in
/// one) the way `stringifyMarkdown` does, trailing newline
/// included.
pub fn write_markdown(root: &Node, opts: &WriteOptions) -> String {
    let mut writer = Writer {
        stack: Vec::new(),
        bullet_current: None,
        bullet_last_used: None,
        index_stack: Vec::new(),
        opts: opts.clone(),
    };
    let mut out = writer.root(root);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn is_phrasing_kind(kind: &Kind) -> bool {
    matches!(
        kind,
        Kind::Text { .. }
            | Kind::Emphasis
            | Kind::Strong
            | Kind::Delete
            | Kind::InlineCode { .. }
            | Kind::Break
            | Kind::Link { .. }
            | Kind::Image { .. }
            | Kind::FootnoteReference { .. }
            | Kind::Html { .. }
    )
}

pub(super) struct Writer {
    pub(super) stack: Vec<&'static str>,
    bullet_current: Option<char>,
    bullet_last_used: Option<char>,
    index_stack: Vec<usize>,
    pub(super) opts: WriteOptions,
}

impl Writer {
    pub(super) fn enter(&mut self, name: &'static str) -> usize {
        self.stack.push(name);
        self.stack.len() - 1
    }

    pub(super) fn exit_to(&mut self, mark: usize) {
        self.stack.truncate(mark);
    }

    fn in_scope(&self, name: &str) -> bool {
        self.stack.contains(&name)
    }

    fn root(&mut self, node: &Node) -> String {
        if node
            .children
            .iter()
            .any(|child| is_phrasing_kind(&child.kind))
        {
            let mark = self.enter("phrasing");
            let value = self.container_phrasing(node, "\n", "\n");
            self.exit_to(mark);
            value
        } else {
            self.container_flow(node, "\n", "\n")
        }
    }

    pub(super) fn container_flow(&mut self, parent: &Node, _before: &str, _after: &str) -> String {
        let mut out = String::new();
        self.index_stack.push(usize::MAX);
        for (index, child) in parent.children.iter().enumerate() {
            *self.index_stack.last_mut().expect("index frame") = index;
            out.push_str(&self.flow_child(child, parent));
            if child.type_name() != "list" {
                self.bullet_last_used = None;
            }
            if index + 1 < parent.children.len() {
                out.push_str(&self.between(child, &parent.children[index + 1], parent));
            }
        }
        self.index_stack.pop();
        out
    }

    fn flow_child(&mut self, node: &Node, parent: &Node) -> String {
        self.handle(node, parent, "\n", "\n")
    }

    pub(super) fn container_phrasing(
        &mut self,
        parent: &Node,
        before: &str,
        after: &str,
    ) -> String {
        let mut out = String::new();
        self.index_stack.push(usize::MAX);
        for (index, child) in parent.children.iter().enumerate() {
            *self.index_stack.last_mut().expect("index frame") = index;
            let child_before: String = if index == 0 {
                before.to_owned()
            } else {
                // The last character of what precedes (an
                // approximation of the token peek JS uses).
                out.chars()
                    .last()
                    .map_or_else(String::new, |c| c.to_string())
            };
            let child_after: String = if index + 1 < parent.children.len() {
                self.peek(&parent.children[index + 1])
            } else {
                after.to_owned()
            };
            out.push_str(&self.handle(child, parent, &child_before, &child_after));
        }
        self.index_stack.pop();
        out
    }

    /// How a node starts when the next sibling looks at it
    /// (`peek` in the JS handlers).
    fn peek(&self, node: &Node) -> String {
        match &node.kind {
            Kind::Text { value } => value
                .chars()
                .next()
                .map_or_else(String::new, |c| c.to_string()),
            Kind::Emphasis => self.opts.emphasis.to_string(),
            Kind::Strong => self.opts.strong.to_string(),
            Kind::Delete => "~".to_owned(),
            Kind::InlineCode { .. } => "`".to_owned(),
            Kind::Break => {
                if self.opts.whatsapp {
                    "\n".to_owned()
                } else {
                    "\\".to_owned()
                }
            }
            Kind::Link { url, title } => {
                if format_link_as_autolink(node, url, title.is_some()) {
                    "<".to_owned()
                } else {
                    "[".to_owned()
                }
            }
            Kind::Image { .. } => "!".to_owned(),
            Kind::FootnoteReference { .. } => "[".to_owned(),
            Kind::Html { .. } => "<".to_owned(),
            _ => String::new(),
        }
    }

    fn between(&mut self, left: &Node, right: &Node, parent: &Node) -> String {
        // The indented-code clauses of `joinDefaults` can
        // only fire with fences off (ours are on), so the
        // comment separator never occurs.
        match join_defaults(left, right, parent, &self.opts) {
            None | Some(1) => "\n\n".to_owned(),
            Some(n) => "\n".repeat(1 + n),
        }
    }
}

/// mdast `joinDefaults` (the indented-code clauses never
/// fire: fences are on).
fn join_defaults(left: &Node, right: &Node, parent: &Node, opts: &WriteOptions) -> Option<usize> {
    let spread = match &parent.kind {
        Kind::List { spread, .. } | Kind::ListItem { spread, .. } => Some(*spread),
        _ => None,
    };
    let spread = spread?;
    if spread {
        return Some(1);
    }
    if matches!(left.kind, Kind::Html { .. })
        && html_kind(left.value().unwrap_or_default()).is_none_or(|kind| kind == 6 || kind == 7)
    {
        return Some(1);
    }
    if left.type_name() == "blockquote" && right.type_name() == "blockquote" {
        return Some(1);
    }
    if matches!(left.kind, Kind::Paragraph)
        && matches!(right.kind, Kind::List { .. })
        && (match &right.kind {
            Kind::List {
                ordered: true,
                start: Some(start),
                ..
            } => *start != 1,
            _ => false,
        } || right
            .children
            .first()
            .is_some_and(|item| item.children.is_empty()))
    {
        return Some(1);
    }
    if left.type_name() == "paragraph" && right.type_name() == "thematicBreak" && opts.rule == '-' {
        return Some(1);
    }
    let mut tail = left;
    while matches!(
        tail.kind,
        Kind::Blockquote | Kind::List { .. } | Kind::ListItem { .. }
    ) && !tail.children.is_empty()
    {
        tail = tail.children.last().expect("non-empty");
    }
    if tail.type_name() != "paragraph" {
        return Some(0);
    }
    if matches!(right.kind, Kind::Html { .. })
        && html_kind(right.value().unwrap_or_default()).is_none_or(|kind| kind == 7)
    {
        return Some(1);
    }
    if (left.type_name() == "paragraph" || !std::ptr::eq(left, tail))
        && (right.type_name() == "paragraph"
            || (right.type_name() == "heading" && heading_as_setext(right)))
    {
        return Some(1);
    }
    Some(0)
}

/// `formatHeadingAsSetext` with default options.
fn heading_as_setext(node: &Node) -> bool {
    let depth = match node.kind {
        Kind::Heading { depth } => depth,
        _ => return false,
    };
    depth < 3 && !to_string(node).is_empty() && has_break_leaf(node)
}

fn has_break_leaf(node: &Node) -> bool {
    node.value()
        .is_some_and(|value| value.contains('\n') || value.contains('\r'))
        || node.type_name() == "break"
        || node.children.iter().any(has_break_leaf)
}

impl Writer {
    fn handle(&mut self, node: &Node, parent: &Node, before: &str, after: &str) -> String {
        match &node.kind {
            Kind::Root => self.root(node),
            Kind::Paragraph => {
                let a = self.enter("paragraph");
                let b = self.enter("phrasing");
                let value = self.container_phrasing(node, before, after);
                self.exit_to(b);
                self.exit_to(a);
                value
            }
            Kind::Heading { depth } => self.heading(node, *depth, before, after),
            Kind::Blockquote => {
                let mark = self.enter("blockquote");
                let inner = self.container_flow(node, before, after);
                self.exit_to(mark);
                indent_lines(&inner, &|line, _index, blank| {
                    if blank {
                        ">".to_owned()
                    } else {
                        format!("> {line}")
                    }
                })
            }
            Kind::List { .. } => self.list(node, parent),
            Kind::ListItem { .. } => self.list_item(node, parent),
            Kind::Code { lang, meta, value } => self.code(value, lang.as_deref(), meta.as_deref()),
            Kind::Html { value } => value.clone(),
            Kind::ThematicBreak => self.opts.rule.to_string().repeat(3),
            Kind::Table { .. } => self.table(node),
            Kind::TableRow => {
                let data = self.table_row_data(node);
                markdown_table(&[data], &[])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            }
            Kind::TableCell => self.table_cell(node, before, after),
            Kind::FootnoteDefinition { .. } => self.footnote_definition(node),
            Kind::Text { value } => {
                if self.opts.whatsapp {
                    whatsapp_text(value, before, after)
                } else {
                    self.safe(value, before, after, &[])
                }
            }
            Kind::Emphasis => self.wrap_phrasing(node, before, after),
            Kind::Strong => self.wrap_phrasing(node, before, after),
            Kind::Delete => self.wrap_phrasing(node, before, after),
            Kind::InlineCode { value } => self.inline_code(value),
            Kind::Break => self.hard_break(before),
            Kind::Link { .. } => self.link(node, before, after),
            Kind::Image { .. } => self.image(node),
            Kind::FootnoteReference { .. } => self.footnote_reference(node),
            Kind::Definition { .. } => self.definition(node),
            Kind::LinkReference { .. } => self.link_reference(node),
            Kind::ImageReference { .. } => self.image_reference(node),
        }
    }

    fn heading(&mut self, node: &Node, depth: u8, _before: &str, _after: &str) -> String {
        let rank = depth.clamp(1, 6);
        if heading_as_setext(node) {
            let a = self.enter("headingSetext");
            let b = self.enter("phrasing");
            let value = self.container_phrasing(node, "\n", "\n");
            self.exit_to(b);
            self.exit_to(a);
            let last_line_start = value.rfind(['\r', '\n']).map_or(0, |at| at + 1);
            let tail_len = utf16_len(&value[last_line_start..]);
            let marker = if rank == 1 { '=' } else { '-' };
            return format!("{value}\n{}", marker.to_string().repeat(tail_len));
        }
        let sequence = "#".repeat(rank as usize);
        let head_before = format!("{sequence} ");
        let a = self.enter("headingAtx");
        let b = self.enter("phrasing");
        let mut value = self.container_phrasing(node, &head_before, "\n");
        self.exit_to(b);
        self.exit_to(a);
        if let Some(first) = value.chars().next()
            && (first == '\t' || first == ' ')
        {
            let encoded = encode_character_reference(first);
            value = format!("{encoded}{}", &value[first.len_utf8()..]);
        }
        if value.is_empty() {
            sequence
        } else {
            format!("{sequence} {value}")
        }
    }

    fn list(&mut self, node: &Node, parent: &Node) -> String {
        let (ordered, start) = match node.kind {
            Kind::List { ordered, start, .. } => (ordered, start),
            _ => unreachable!(),
        };
        let _ = start;
        let mark = self.enter("list");
        let mut bullet = if ordered {
            self.opts.bullet_ordered
        } else {
            self.opts.bullet
        };
        let bullet_other = if ordered {
            if bullet == '.' { ')' } else { '.' }
        } else if bullet == '*' {
            '-'
        } else {
            '*'
        };
        let mut use_different = parent.type_name() != "root"
            && self.bullet_last_used.is_some_and(|used| used == bullet);
        if !ordered {
            let first_item = node.children.first();
            if (bullet == '*' || bullet == '-')
                && first_item.is_some_and(|item| item.children.is_empty())
                && self.stack.len() >= 3
                && self.stack[self.stack.len() - 1] == "list"
                && self.stack[self.stack.len() - 2] == "listItem"
                && self.stack[self.stack.len() - 3] == "list"
                && self
                    .index_stack
                    .iter()
                    .rev()
                    .take(3)
                    .all(|index| *index == 0)
            {
                use_different = true;
            }
            if self.opts.rule == bullet
                && node.children.iter().any(|item| {
                    item.children
                        .first()
                        .is_some_and(|first| first.type_name() == "thematicBreak")
                })
            {
                use_different = true;
            }
        }
        if use_different {
            bullet = bullet_other;
        }
        let previous_current = self.bullet_current;
        self.bullet_current = Some(bullet);
        let value = self.container_flow(node, "\n", "\n");
        self.bullet_last_used = Some(bullet);
        self.bullet_current = previous_current;
        self.exit_to(mark);
        value
    }

    fn list_item(&mut self, node: &Node, parent: &Node) -> String {
        let mut bullet = self.bullet_current.unwrap_or(self.opts.bullet).to_string();
        if let Kind::List {
            ordered: true,
            start,
            ..
        } = parent.kind
        {
            let number = start.unwrap_or(1)
                + parent
                    .children
                    .iter()
                    .position(|child| std::ptr::eq(child, node))
                    .unwrap_or(0) as i64;
            bullet = format!("{number}{bullet}");
        }
        let size = bullet.chars().count() + 1;
        let marker = format!("{}{}", bullet, " ".repeat(size - bullet.chars().count()));
        let mark = self.enter("listItem");
        let inner = self.container_flow(node, "\n", "\n");
        self.exit_to(mark);
        let bullet_owned = bullet.clone();
        let size_owned = size;
        indent_lines(&inner, &|line, index, blank| {
            if index > 0 {
                if blank {
                    String::new()
                } else {
                    format!("{}{line}", " ".repeat(size_owned))
                }
            } else if blank {
                bullet_owned.clone()
            } else {
                format!("{marker}{line}")
            }
        })
    }

    fn code(&mut self, raw_value: &str, lang: Option<&str>, meta: Option<&str>) -> String {
        let raw = raw_value;
        let marker = self.opts.fence;
        let longest = {
            let (mut best, mut run) = (0usize, 0usize);
            for ch in raw.chars() {
                if ch == marker {
                    run += 1;
                    best = best.max(run);
                } else {
                    run = 0;
                }
            }
            best
        };
        let sequence = marker.to_string().repeat((longest + 1).max(3));
        let suffix: &'static str = if marker == '`' {
            "GraveAccent"
        } else {
            "Tilde"
        };
        let lang_construct: &'static str = match suffix {
            "GraveAccent" => "codeFencedLangGraveAccent",
            _ => "codeFencedLangTilde",
        };
        let meta_construct: &'static str = match suffix {
            "GraveAccent" => "codeFencedMetaGraveAccent",
            _ => "codeFencedMetaTilde",
        };
        let outer = self.enter("codeFenced");
        let mut value = sequence.clone();
        if let Some(lang) = lang {
            let mark = self.enter(lang_construct);
            let before = value.clone();
            value.push_str(&self.safe(lang, &before, " ", &['`']));
            self.exit_to(mark);
        }
        if lang.is_some()
            && let Some(meta) = meta
        {
            let mark = self.enter(meta_construct);
            value.push(' ');
            let before = value.clone();
            value.push_str(&self.safe(meta, &before, "\n", &['`']));
            self.exit_to(mark);
        }
        value.push('\n');
        if !raw.is_empty() {
            value.push_str(raw);
            value.push('\n');
        }
        value.push_str(&sequence);
        self.exit_to(outer);
        value
    }

    /// Emphasis/strong/delete wrapping (the attention
    /// re-pairing of `container-phrasing` is not ported;
    /// see the module note).
    fn wrap_phrasing(&mut self, node: &Node, before: &str, after: &str) -> String {
        let mark = self.enter("phrasing");
        let (inner_before, inner_after) = if self.opts.whatsapp {
            let marker = match &node.kind {
                Kind::Strong => "*",
                Kind::Emphasis => "_",
                _ => "~",
            };
            (marker.to_owned(), marker.to_owned())
        } else {
            (before.to_owned(), after.to_owned())
        };
        let inner = self.container_phrasing(node, &inner_before, &inner_after);
        self.exit_to(mark);
        let marker = match &node.kind {
            Kind::Strong => {
                if self.opts.whatsapp {
                    "*".to_owned()
                } else {
                    self.opts.strong.to_string().repeat(2)
                }
            }
            Kind::Emphasis => self.opts.emphasis.to_string(),
            _ => {
                if self.opts.whatsapp {
                    "~".to_owned()
                } else {
                    "~~".to_owned()
                }
            }
        };
        format!("{marker}{inner}{marker}")
    }

    fn hard_break(&self, before: &str) -> String {
        if self.opts.whatsapp {
            return "\n".to_owned();
        }
        for pattern in UNSAFE_PATTERNS {
            if pattern.character == '\n'
                && pattern.before.is_none()
                && pattern.after.is_none()
                && pattern_in_scope(&self.stack, pattern)
            {
                return if before.ends_with(['\t', ' ']) {
                    String::new()
                } else {
                    " ".to_owned()
                };
            }
        }
        "\\\n".to_owned()
    }

    fn inline_code(&mut self, raw_value: &str) -> String {
        let mut value = raw_value.to_owned();
        let mut sequence = "`".to_owned();
        while contains_exact_backtick_run(&value, sequence.len()) {
            sequence.push('`');
        }
        if value.chars().any(|c| !matches!(c, '\n' | '\r' | ' '))
            && (((value.starts_with(['\n', '\r', ' '])) && value.ends_with(['\n', '\r', ' ']))
                || value.starts_with('`')
                || value.ends_with('`'))
        {
            value = format!(" {value} ");
        }
        value = replace_at_break_newlines(&value);
        let mut out = format!("{sequence}{value}{sequence}");
        // GFM table cells escape pipes even in code.
        if self.in_scope("tableCell") {
            out = escape_pipes_in_code(&out);
        }
        out
    }
}

pub(super) fn format_link_as_autolink(node: &Node, url: &str, has_title: bool) -> bool {
    if has_title || url.is_empty() || node.children.len() != 1 {
        return false;
    }
    if !matches!(&node.children[0].kind, Kind::Text { .. }) {
        return false;
    }
    let raw = to_string(node);
    if raw != url && format!("mailto:{raw}") != url {
        return false;
    }
    // Scheme, then no controls, space or angle brackets.
    let scheme_ok = {
        let mut chars = url.chars();
        match chars.next() {
            Some(first) if first.is_ascii_alphabetic() => {
                let rest: String = chars.take_while(|c| *c != ':').collect();
                url.len() > rest.len() + 1
                    && rest
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            }
            _ => false,
        }
    };
    scheme_ok
        && !url
            .chars()
            .any(|c| (c as u32) < 0x20 || c == ' ' || c == '<' || c == '>' || c == '\u{7f}')
}

pub(super) fn needs_enclosed_destination(url: &str) -> bool {
    url.starts_with('<')
        || url
            .chars()
            .any(|c| (c as u32) <= 0x20 || (c as u32) == 0x7f)
}

pub(super) fn association_id(identifier: &str, label: &Option<String>) -> String {
    match label {
        Some(label) if !label.is_empty() => label.clone(),
        _ => decode_string(identifier),
    }
}

/// micromark `decodeString`: backslash escapes and character
/// references decoded (unknown references stay literal).
fn decode_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some(next) if next.is_ascii_punctuation() => out.push(next),
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                }
                None => out.push('\\'),
            }
        } else if ch == '&' {
            let rest: String = chars.clone().take(12).collect();
            if let Some(decoded) = decode_reference(&rest) {
                let consumed = decoded.1;
                out.push(decoded.0);
                for _ in 0..consumed {
                    chars.next();
                }
            } else {
                out.push('&');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn decode_reference(rest: &str) -> Option<(char, usize)> {
    let semi = rest.find(';')?;
    let body = &rest[..semi];
    if let Some(hex) = body.strip_prefix("#x").or_else(|| body.strip_prefix("#X")) {
        let code = u32::from_str_radix(hex, 16).ok()?;
        let ch = char::from_u32(code)?;
        // The consumed count includes the leading `&` handled
        // by the caller loop's peek offset: body chars + `;`.
        return Some((ch, body.chars().count() + 1));
    }
    if let Some(dec) = body.strip_prefix('#') {
        let code: u32 = dec.parse().ok()?;
        let ch = char::from_u32(code)?;
        return Some((ch, body.chars().count() + 1));
    }
    let named = match body {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => return None,
    };
    Some((named, body.chars().count() + 1))
}

impl Writer {
    pub(super) fn safe(&self, input: &str, before: &str, after: &str, encode: &[char]) -> String {
        super::safe::safe_encode(&self.stack, input, before, after, encode)
    }
}

const HTML_BLOCK_NAMES: &[&str] = &[
    "address",
    "article",
    "aside",
    "base",
    "basefont",
    "blockquote",
    "body",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hr",
    "html",
    "iframe",
    "legend",
    "li",
    "link",
    "main",
    "menu",
    "menuitem",
    "nav",
    "noframes",
    "ol",
    "optgroup",
    "option",
    "p",
    "param",
    "search",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "ul",
];
const HTML_RAW_NAMES: &[&str] = &["pre", "script", "style", "textarea"];

/// `htmlKind`: which HTML block kind a value starts.
fn html_kind(value: &str) -> Option<u8> {
    let chars: Vec<char> = value.chars().collect();
    let mut index = 0;
    let mut code = chars.get(index).copied();
    while matches!(code, Some('\t' | ' ')) {
        index += 1;
        code = chars.get(index).copied();
    }
    if code != Some('<') {
        return None;
    }
    index += 1;
    code = chars.get(index).copied();
    if code == Some('!') {
        index += 1;
        code = chars.get(index).copied();
        return match code {
            Some('-') => Some(2),
            Some('[') => Some(5),
            Some(c) if c.is_ascii_alphabetic() => Some(4),
            _ => None,
        };
    }
    if code == Some('?') {
        return Some(3);
    }
    let closing = code == Some('/');
    if closing {
        index += 1;
        code = chars.get(index).copied();
    }
    if !code.is_some_and(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let start = index;
    while let Some(c) = chars.get(index).copied() {
        if c == '-' || c.is_ascii_alphanumeric() {
            index += 1;
        } else {
            break;
        }
    }
    let name: String = chars[start..index]
        .iter()
        .collect::<String>()
        .to_lowercase();
    if !closing && HTML_RAW_NAMES.contains(&name.as_str()) {
        return Some(7);
    }
    if HTML_BLOCK_NAMES.contains(&name.as_str()) {
        Some(6)
    } else {
        Some(7)
    }
}
