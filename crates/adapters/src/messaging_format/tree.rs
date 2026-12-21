//! The split tree: an mdast-shaped tree built from comrak
//! (MSG-25 build step 1; TS `markdown-split.ts` reads the
//! `chat` package's mdast `Node`), the plain-text reading,
//! and the markdown writer (a port of
//! `mdast-util-to-markdown` defaults plus the GFM table and
//! footnote handlers, sans the attention re-pairing in
//! `container-phrasing` — pieces keep their shells, so the
//! simple marker wrapping matches on the shapes splitting
//! produces).

use comrak::nodes::{AstNode, NodeValue};
use comrak::{Arena, Options};

/// Nesting bound for parsing and every tree walk (MSG-25
/// build step 4): deeper input takes the plain-text path.
pub const MAX_DEPTH: usize = 100;

/// The tree failed the depth bound; the caller falls back
/// to splitting the body as plain text (F10).
#[derive(Debug)]
pub struct TooDeep;

/// Table column alignment (mdast `align`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// How a reference link/image was written (mdast
/// `referenceType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefType {
    Full,
    Collapsed,
    Shortcut,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Root,
    Paragraph,
    Heading {
        depth: u8,
    },
    Blockquote,
    List {
        ordered: bool,
        start: Option<i64>,
        spread: bool,
    },
    ListItem {
        checked: Option<bool>,
        spread: bool,
    },
    Code {
        lang: Option<String>,
        meta: Option<String>,
        value: String,
    },
    Html {
        value: String,
    },
    ThematicBreak,
    Table {
        align: Vec<Option<Align>>,
    },
    TableRow,
    TableCell,
    FootnoteDefinition {
        identifier: String,
        label: Option<String>,
    },
    FootnoteReference {
        identifier: String,
        label: Option<String>,
    },
    Definition {
        identifier: String,
        label: Option<String>,
        url: String,
        title: Option<String>,
    },
    Text {
        value: String,
    },
    Emphasis,
    Strong,
    Delete,
    InlineCode {
        value: String,
    },
    Break,
    Link {
        url: String,
        title: Option<String>,
    },
    Image {
        url: String,
        title: Option<String>,
        alt: String,
    },
    LinkReference {
        identifier: String,
        label: Option<String>,
        ref_type: RefType,
    },
    ImageReference {
        identifier: String,
        label: Option<String>,
        alt: String,
        ref_type: RefType,
    },
}

/// One mdast-shaped node. `range` is the byte span in the
/// parsed source (only block spans are read, for verbatim
/// whole-block slices); `from_source` marks a node still
/// identical to its parsed original, shell included.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub kind: Kind,
    pub children: Vec<Node>,
    pub range: Option<(usize, usize)>,
    pub from_source: bool,
}

impl Node {
    pub fn new(kind: Kind) -> Self {
        Node {
            kind,
            children: Vec::new(),
            range: None,
            from_source: false,
        }
    }

    pub fn with_children(kind: Kind, children: Vec<Node>) -> Self {
        Node {
            kind,
            children,
            range: None,
            from_source: false,
        }
    }

    pub fn text(value: impl Into<String>) -> Self {
        Node::new(Kind::Text {
            value: value.into(),
        })
    }

    pub fn paragraph(children: Vec<Node>) -> Self {
        Node::with_children(Kind::Paragraph, children)
    }

    /// The mdast `type` name (TS reads `node.type`).
    pub fn type_name(&self) -> &'static str {
        match &self.kind {
            Kind::Root => "root",
            Kind::Paragraph => "paragraph",
            Kind::Heading { .. } => "heading",
            Kind::Blockquote => "blockquote",
            Kind::List { .. } => "list",
            Kind::ListItem { .. } => "listItem",
            Kind::Code { .. } => "code",
            Kind::Html { .. } => "html",
            Kind::ThematicBreak => "thematicBreak",
            Kind::Table { .. } => "table",
            Kind::TableRow => "tableRow",
            Kind::TableCell => "tableCell",
            Kind::FootnoteDefinition { .. } => "footnoteDefinition",
            Kind::FootnoteReference { .. } => "footnoteReference",
            Kind::Definition { .. } => "definition",
            Kind::Text { .. } => "text",
            Kind::Emphasis => "emphasis",
            Kind::Strong => "strong",
            Kind::Delete => "delete",
            Kind::InlineCode { .. } => "inlineCode",
            Kind::Break => "break",
            Kind::Link { .. } => "link",
            Kind::Image { .. } => "image",
            Kind::LinkReference { .. } => "linkReference",
            Kind::ImageReference { .. } => "imageReference",
        }
    }

    /// The mdast `value` field (text-like leaves only).
    pub fn value(&self) -> Option<&str> {
        match &self.kind {
            Kind::Text { value }
            | Kind::Code { value, .. }
            | Kind::InlineCode { value }
            | Kind::Html { value } => Some(value),
            _ => None,
        }
    }

    /// The mdast `alt` field (images only).
    pub fn alt(&self) -> Option<&str> {
        match &self.kind {
            Kind::Image { alt, .. } | Kind::ImageReference { alt, .. } => Some(alt),
            _ => None,
        }
    }
}

/// Parse Markdown into the split tree (remark-gfm's job in
/// TS: CommonMark plus strikethrough, tables, autolink
/// literals and footnotes). Reference links arrive already
/// resolved inline — comrak has no reference nodes — and
/// unresolved references stay literal text.
///
/// Source positions become byte ranges into `source`.
pub fn parse_markdown(source: &str) -> Result<Node, TooDeep> {
    let arena = Arena::new();
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.footnotes = true;
    options.parse.leave_link_reference_definitions = true;
    let root = comrak::parse_document(&arena, source, &options);
    let line_starts = line_starts(source);
    convert(root, source, &line_starts, 0)
}

fn line_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (index, byte) in source.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(index + 1);
        }
    }
    starts
}

/// comrak columns count bytes from the line start (1-based);
/// the end position names the last character, so the
/// exclusive end steps over that character.
fn byte_range(
    source: &str,
    line_starts: &[usize],
    pos: &comrak::nodes::Sourcepos,
) -> Option<(usize, usize)> {
    let offset_of = |line: usize, column: usize| -> Option<usize> {
        if line == 0 || column == 0 {
            return None;
        }
        let start = *line_starts.get(line - 1)?;
        let offset = start.checked_add(column - 1)?;
        (offset <= source.len()).then_some(offset)
    };
    let start = offset_of(pos.start.line, pos.start.column)?;
    let end_char = offset_of(pos.end.line, pos.end.column)?;
    let tail = source.get(end_char..)?;
    let end = end_char + tail.chars().next().map_or(0, char::len_utf8);
    Some((start, end.min(source.len())))
}

/// mdast identifier normalisation (micromark: trim, collapse
/// whitespace runs to one space), lower-cased as TS stores it.
fn normalize_identifier(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut pending_space = false;
    for ch in label.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.extend(ch.to_lowercase());
        }
    }
    out
}

fn convert<'a>(
    node: &'a AstNode<'a>,
    source: &str,
    line_starts: &[usize],
    depth: usize,
) -> Result<Node, TooDeep> {
    if depth > MAX_DEPTH {
        return Err(TooDeep);
    }
    let range = byte_range(source, line_starts, &node.data.borrow().sourcepos);
    let mut children: Vec<Node> = Vec::new();
    for child in node.children() {
        if matches!(child.data.borrow().value, NodeValue::SoftBreak) {
            // mdast text carries soft breaks as `\n` in the value.
            let soft_range = byte_range(source, line_starts, &child.data.borrow().sourcepos);
            match children.last_mut() {
                Some(Node {
                    kind: Kind::Text { value },
                    range: text_range,
                    ..
                }) => {
                    value.push('\n');
                    if let (Some(existing), Some(soft)) = (*text_range, soft_range) {
                        *text_range = Some((existing.0, soft.1));
                    }
                }
                _ => {
                    let mut text = Node::text("\n");
                    text.range = soft_range;
                    text.from_source = true;
                    children.push(text);
                }
            }
            continue;
        }
        if matches!(child.data.borrow().value, NodeValue::TaskItem(_)) {
            continue; // folded into the list item below
        }
        children.push(convert(child, source, line_starts, depth + 1)?);
    }
    Ok(finish(node, source, children, range))
}

fn title_or_none(title: &str) -> Option<String> {
    (!title.is_empty()).then(|| title.to_owned())
}

fn code_value(literal: &str) -> String {
    // mdast values drop the final line ending.
    literal.strip_suffix('\n').unwrap_or(literal).to_owned()
}

fn finish<'a>(
    node: &'a AstNode<'a>,
    source: &str,
    mut children: Vec<Node>,
    range: Option<(usize, usize)>,
) -> Node {
    use comrak::nodes::{ListType, NodeValue as V, TableAlignment};
    let data = node.data.borrow();
    let kind = match &data.value {
        V::Document => Kind::Root,
        V::Paragraph => Kind::Paragraph,
        V::Heading(heading) => Kind::Heading {
            depth: heading.level,
        },
        V::BlockQuote | V::MultilineBlockQuote(_) => Kind::Blockquote,
        V::List(list) => {
            // comrak reports tightness per list; mdast keeps
            // it per item. A loose list spreads its items.
            for child in &mut children {
                if let Kind::ListItem { spread, .. } = &mut child.kind {
                    *spread = !list.tight;
                }
            }
            Kind::List {
                ordered: list.list_type == ListType::Ordered,
                start: (list.list_type == ListType::Ordered).then_some(list.start as i64),
                spread: !list.tight,
            }
        }
        V::Item(_) => {
            let checked = node.children().find_map(|child| {
                if let V::TaskItem(task) = &child.data.borrow().value {
                    Some(task.symbol.is_some())
                } else {
                    None
                }
            });
            Kind::ListItem {
                checked,
                spread: false,
            }
        }
        V::CodeBlock(code) => {
            let (lang, meta) = split_info(&code.info);
            Kind::Code {
                lang,
                meta,
                value: code_value(&code.literal),
            }
        }
        V::HtmlBlock(html) => Kind::Html {
            value: html.literal.trim_end_matches('\n').to_owned(),
        },
        V::HtmlInline(literal) => Kind::Html {
            value: literal.clone(),
        },
        V::ThematicBreak(_) => Kind::ThematicBreak,
        V::Table(table) => Kind::Table {
            align: table
                .alignments
                .iter()
                .map(|align| match align {
                    TableAlignment::Left => Some(Align::Left),
                    TableAlignment::Center => Some(Align::Center),
                    TableAlignment::Right => Some(Align::Right),
                    TableAlignment::None => None,
                })
                .collect(),
        },
        V::TableRow(_) => Kind::TableRow,
        V::TableCell => Kind::TableCell,
        V::FootnoteDefinition(def) => Kind::FootnoteDefinition {
            identifier: normalize_identifier(&def.name),
            label: Some(def.name.clone()),
        },
        V::FootnoteReference(reference) => Kind::FootnoteReference {
            identifier: normalize_identifier(&reference.name),
            label: Some(reference.name.clone()),
        },
        V::Text(literal) => Kind::Text {
            value: literal.clone().into_owned(),
        },
        V::SoftBreak => Kind::Text {
            value: "\n".to_owned(),
        },
        V::LineBreak => Kind::Break,
        V::Emph(_) => Kind::Emphasis,
        V::Strong(_) => Kind::Strong,
        V::Strikethrough(_) => Kind::Delete,
        V::Code(code) => Kind::InlineCode {
            value: code.literal.clone(),
        },
        V::Link(link) => {
            if let Some((identifier, label, ref_type)) = reference_form(source, range, false) {
                Kind::LinkReference {
                    identifier,
                    label,
                    ref_type,
                }
            } else {
                Kind::Link {
                    url: link.url.clone(),
                    title: title_or_none(&link.title),
                }
            }
        }
        V::Image(image) => {
            let alt = children.iter().map(to_string).collect();
            let kind =
                if let Some((identifier, label, ref_type)) = reference_form(source, range, true) {
                    Kind::ImageReference {
                        identifier,
                        label,
                        alt,
                        ref_type,
                    }
                } else {
                    Kind::Image {
                        url: image.url.clone(),
                        title: title_or_none(&image.title),
                        alt,
                    }
                };
            return Node {
                kind,
                children: Vec::new(),
                range,
                from_source: true,
            };
        }
        V::LinkReferenceDefinition(def) => Kind::Definition {
            identifier: normalize_identifier(&def.label),
            label: Some(def.label.clone()),
            url: def.url.clone(),
            title: title_or_none(&def.title),
        },
        // Extensions left off and other kinds that cannot
        // appear under our options: keep their inline
        // content readable as a paragraph.
        _ => Kind::Paragraph,
    };
    Node {
        kind,
        children,
        range,
        from_source: true,
    }
}

/// comrak resolves references during parsing; the source
/// slice still shows the written form. Rebuild the mdast
/// reference (`[text][label]`, `[text][]`, `[label]`) from
/// it so fits and whole-body checks see TS's tree.
fn reference_form(
    source: &str,
    range: Option<(usize, usize)>,
    image: bool,
) -> Option<(String, Option<String>, RefType)> {
    let (start, end) = range?;
    let slice = source.get(start..end)?;
    let inner = if image {
        slice.strip_prefix('!')?
    } else {
        slice
    };
    if !inner.starts_with('[') {
        return None;
    }
    // The bracket matching the first `[` (escapes skipped).
    let bytes: Vec<char> = inner.chars().collect();
    let mut depth = 0i32;
    let mut index = 0;
    let mut close: Option<usize> = None;
    while index < bytes.len() {
        match bytes[index] {
            '\\' => index += 1,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(index);
                    break;
                }
            }
            _ => {}
        }
        index += 1;
    }
    let close = close?;
    let text_raw: String = bytes[1..close].iter().collect();
    let after: String = bytes[close + 1..].iter().collect();
    if after.is_empty() {
        return Some((
            normalize_identifier(&text_raw),
            Some(text_raw),
            RefType::Shortcut,
        ));
    }
    let rest = after.strip_prefix('[')?;
    let label_raw = rest.strip_suffix(']')?;
    if label_raw.contains(']') {
        return None;
    }
    if label_raw.is_empty() {
        Some((
            normalize_identifier(&text_raw),
            Some(text_raw),
            RefType::Collapsed,
        ))
    } else {
        Some((
            normalize_identifier(label_raw),
            Some(label_raw.to_owned()),
            RefType::Full,
        ))
    }
}

/// mdast splits the info string into `lang` (first word) and
/// `meta` (the rest).
fn split_info(info: &str) -> (Option<String>, Option<String>) {
    let info = info.trim();
    if info.is_empty() {
        return (None, None);
    }
    match info.find([' ', '\t']) {
        Some(at) => {
            let meta = info[at..].trim_start();
            (
                Some(info[..at].to_owned()),
                (!meta.is_empty()).then(|| meta.to_owned()),
            )
        }
        None => (Some(info.to_owned()), None),
    }
}

/// JS string length: UTF-16 code units (the platform limits
/// count these; Rust strings are UTF-8).
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `mdast-util-to-string`: values and alts, children joined
/// with nothing between.
pub fn to_string(node: &Node) -> String {
    if let Some(value) = node.value() {
        return value.to_owned();
    }
    if let Some(alt) = node.alt()
        && !alt.is_empty()
    {
        return alt.to_owned();
    }
    node.children.iter().map(to_string).collect()
}

fn child_plain(children: &[Node], separator: &str, keep_empty: bool) -> String {
    let texts: Vec<String> = children.iter().map(plain_text).collect();
    if keep_empty {
        texts.join(separator)
    } else {
        texts
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(separator)
    }
}

/// The `chat` package's `toPlainText`, node for node.
pub fn plain_text(node: &Node) -> String {
    if let Some(value) = node.value() {
        return value.to_owned();
    }
    if let Some(alt) = node.alt() {
        return alt.to_owned();
    }
    match &node.kind {
        Kind::Root => child_plain(&node.children, "\n\n", false),
        Kind::List { .. } => child_plain(&node.children, "\n", false),
        Kind::Table { .. } => node
            .children
            .iter()
            .map(plain_text)
            .filter(|row| !row.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Kind::ListItem { .. } | Kind::Blockquote => child_plain(&node.children, "\n", false),
        Kind::TableRow => child_plain(&node.children, "\t", true),
        Kind::Break => "\n".to_owned(),
        Kind::ThematicBreak => String::new(),
        _ => child_plain(&node.children, "", false),
    }
}

/// Indent every line of `value` with `map` (mdast
/// `indentLines`): blank lines report `blank = true`.
pub(super) fn indent_lines(value: &str, map: &dyn Fn(&str, usize, bool) -> String) -> String {
    let mut result = String::new();
    let mut start = 0;
    let mut line = 0;
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\n' || bytes[index] == b'\r' {
            let slice = &value[start..index];
            result.push_str(&map(slice, line, slice.is_empty()));
            let eol_len =
                if bytes[index] == b'\r' && index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
                    2
                } else {
                    1
                };
            result.push_str(&value[index..index + eol_len]);
            index += eol_len;
            start = index;
            line += 1;
        } else {
            index += 1;
        }
    }
    let slice = &value[start..];
    result.push_str(&map(slice, line, slice.is_empty()));
    result
}

/// `markdown-table` with the GFM handler's settings
/// (padding and aligned delimiters on, rows not filled).
pub(super) fn markdown_table(matrix: &[Vec<String>], align: &[Option<Align>]) -> String {
    let most_cells = matrix.iter().map(Vec::len).max().unwrap_or(0);
    let alignments: Vec<Option<Align>> = (0..most_cells)
        .map(|column| align.get(column).copied().flatten())
        .collect();
    let mut longest: Vec<usize> = vec![0; most_cells];
    let sizes_of =
        |row: &[String]| -> Vec<usize> { row.iter().map(|cell| utf16_len(cell)).collect() };
    let mut size_matrix: Vec<Vec<usize>> = Vec::new();
    for row in matrix {
        let sizes = sizes_of(row);
        for (column, size) in sizes.iter().enumerate() {
            longest[column] = longest[column].max(*size);
        }
        size_matrix.push(sizes);
    }
    // The delimiter row.
    let mut delimiter: Vec<String> = Vec::new();
    let mut delimiter_sizes: Vec<usize> = Vec::new();
    for column in 0..most_cells {
        let (before, after) = match alignments[column] {
            Some(Align::Center) => (":", ":"),
            Some(Align::Left) => (":", ""),
            Some(Align::Right) => ("", ":"),
            None => ("", ""),
        };
        let dashes = longest[column]
            .saturating_sub(before.len() + after.len())
            .max(1);
        let cell = format!("{before}{}{after}", "-".repeat(dashes));
        let size = cell.len();
        if size > longest[column] {
            longest[column] = size;
        }
        delimiter_sizes.push(size);
        delimiter.push(cell);
    }
    let mut full: Vec<Vec<String>> = Vec::new();
    let mut full_sizes: Vec<Vec<usize>> = Vec::new();
    if let Some(first) = matrix.first() {
        full.push(first.clone());
        full_sizes.push(size_matrix.first().cloned().unwrap_or_default());
    }
    full.push(delimiter);
    full_sizes.push(delimiter_sizes);
    full.extend(matrix.iter().skip(1).cloned());
    full_sizes.extend(size_matrix.into_iter().skip(1));

    let mut lines = Vec::new();
    for (row_index, row) in full.iter().enumerate() {
        let cells_in_row = if row_index == 1 {
            full.first().map_or(1, Vec::len).max(1)
        } else {
            row.len().max(1)
        };
        let sizes = &full_sizes[row_index];
        let mut line = String::new();
        for (column, &widest) in longest.iter().enumerate().take(cells_in_row) {
            let cell = row.get(column).map_or("", String::as_str);
            let pad = widest.saturating_sub(sizes.get(column).copied().unwrap_or(0));
            let (before_pad, after_pad) = match alignments.get(column).copied().flatten() {
                Some(Align::Right) => (" ".repeat(pad), String::new()),
                Some(Align::Center) => {
                    let before = " ".repeat(pad.div_ceil(2));
                    let after = " ".repeat(pad / 2);
                    (before, after)
                }
                _ => (String::new(), " ".repeat(pad)),
            };
            line.push('|');
            line.push(' ');
            line.push_str(&before_pad);
            line.push_str(cell);
            line.push_str(&after_pad);
            line.push(' ');
            line.push('|');
        }
        lines.push(line);
    }
    lines.join("\n")
}

/// `tableToAscii` (chat core): the header row, a dash rule,
/// then the data rows, columns padded to their widest cell.
pub(super) fn table_to_ascii(node: &Node) -> String {
    let rows: Vec<Vec<String>> = node
        .children
        .iter()
        .map(|row| row.children.iter().map(to_string).collect())
        .collect();
    if rows.is_empty() {
        return String::new();
    }
    table_element_to_ascii(&rows[0], &rows[1..])
}

pub(super) fn table_element_to_ascii(headers: &[String], rows: &[Vec<String>]) -> String {
    let col_count = rows
        .iter()
        .map(Vec::len)
        .chain(std::iter::once(headers.len()))
        .max()
        .unwrap_or(0);
    if col_count == 0 {
        return String::new();
    }
    let mut widths = vec![0usize; col_count];
    let all_rows: Vec<&[String]> = std::iter::once(headers)
        .chain(rows.iter().map(Vec::as_slice))
        .collect();
    for row in all_rows {
        for (column, cell) in row.iter().enumerate() {
            widths[column] = widths[column].max(utf16_len(cell));
        }
    }
    let format_row = |cells: &[String]| -> String {
        (0..col_count)
            .map(|column| {
                let cell = cells.get(column).map_or("", String::as_str);
                let pad = widths[column].saturating_sub(utf16_len(cell));
                format!("{cell}{}", " ".repeat(pad))
            })
            .collect::<Vec<_>>()
            .join(" | ")
            .trim_end()
            .to_owned()
    };
    let mut lines = vec![format_row(headers)];
    lines.push(
        widths
            .iter()
            .map(|width| "-".repeat(*width))
            .collect::<Vec<_>>()
            .join("-|-"),
    );
    for row in rows {
        lines.push(format_row(row));
    }
    lines.join("\n")
}
