//! Link, image, footnote and reference handlers for the
//! writer (split out of `writer.rs` at the line cap).

use super::tree::{Kind, Node, RefType, to_string};
use super::writer::{Writer, association_id, needs_enclosed_destination};

impl Writer {
    pub(super) fn footnote_reference(&mut self, node: &Node) -> String {
        let (identifier, label) = match &node.kind {
            Kind::FootnoteReference { identifier, label } => (identifier, label),
            _ => unreachable!(),
        };
        let a = self.enter("footnoteReference");
        let b = self.enter("reference");
        let value = self.safe(&association_id(identifier, label), "[^", "]", &[]);
        self.exit_to(b);
        self.exit_to(a);
        format!("[^{value}]")
    }

    pub(super) fn footnote_definition(&mut self, node: &Node) -> String {
        let (identifier, label) = match &node.kind {
            Kind::FootnoteDefinition { identifier, label } => (identifier, label),
            _ => unreachable!(),
        };
        let a = self.enter("footnoteDefinition");
        let b = self.enter("label");
        let id = self.safe(&association_id(identifier, label), "[^", "]", &[]);
        self.exit_to(b);
        let mut value = format!("[^{id}]:");
        if !node.children.is_empty() {
            let inner = self.container_flow(node, "\n", "\n");
            let indented = super::tree::indent_lines(&inner, &|line, index, blank| {
                if index == 0 || blank {
                    line.to_owned()
                } else {
                    format!("    {line}")
                }
            });
            value.push(' ');
            value.push_str(&indented);
        }
        self.exit_to(a);
        value
    }

    pub(super) fn link(&mut self, node: &Node, before: &str, _after: &str) -> String {
        let (url, title) = match &node.kind {
            Kind::Link { url, title } => (url.clone(), title.clone()),
            _ => unreachable!(),
        };
        let quote = self.opts.quote;
        if super::writer::format_link_as_autolink(node, &url, title.is_some()) {
            let kept: Vec<&'static str> = self
                .stack
                .iter()
                .filter(|entry| **entry != "phrasing")
                .copied()
                .collect();
            let saved = std::mem::replace(&mut self.stack, kept);
            let mark = self.enter("autolink");
            let inner_before = String::from("<");
            let inner = self.container_phrasing(node, &inner_before, ">");
            self.exit_to(mark);
            self.stack = saved;
            return format!("<{inner}>");
        }
        let outer = self.enter("link");
        let label_mark = self.enter("label");
        let text = self.container_phrasing(node, "[", "](");
        self.exit_to(label_mark);
        let mut value = format!("[{text}](");
        let enclose = needs_enclosed_destination(&url);
        let mut title = title;
        if title.is_none() && !enclose && matches!(before.chars().last(), Some('\n' | '\r')) {
            let chars: Vec<char> = text.chars().collect();
            let mut index = 0;
            while index < chars.len() && chars[index] != ']' {
                index += if chars[index] == '\\' { 2 } else { 1 };
            }
            if chars.get(index + 1) == Some(&':') {
                title = Some(String::new());
            }
        }
        if (url.is_empty() && title.is_some()) || enclose {
            let mark = self.enter("destinationLiteral");
            let url_before = value.clone();
            value.push('<');
            value.push_str(&self.safe(&url, &url_before, ">", &[]));
            value.push('>');
            self.exit_to(mark);
        } else {
            let mark = self.enter("destinationRaw");
            let url_before = value.clone();
            let url_after = if title.is_some() { " " } else { ")" };
            value.push_str(&self.safe(&url, &url_before, url_after, &[]));
            self.exit_to(mark);
        }
        if let Some(title) = &title {
            let suffix = if quote == '"' {
                "titleQuote"
            } else {
                "titleApostrophe"
            };
            let mark = self.enter_static(suffix);
            value.push(' ');
            value.push(quote);
            let title_before = value.clone();
            value.push_str(&self.safe(title, &title_before, &quote.to_string(), &[]));
            value.push(quote);
            self.exit_to(mark);
        }
        value.push(')');
        self.exit_to(outer);
        value
    }

    pub(super) fn enter_static(&mut self, name: &str) -> usize {
        let leaked: &'static str = match name {
            "titleQuote" => "titleQuote",
            _ => "titleApostrophe",
        };
        self.enter(leaked)
    }

    pub(super) fn image(&mut self, node: &Node) -> String {
        let (url, title, alt) = match &node.kind {
            Kind::Image { url, title, alt } => (url.clone(), title.clone(), alt.clone()),
            _ => unreachable!(),
        };
        let quote = self.opts.quote;
        let outer = self.enter("image");
        let label_mark = self.enter("label");
        let alt_text = self.safe(&alt, "![", "]", &[]);
        self.exit_to(label_mark);
        let mut value = format!("![{alt_text}](");
        if (url.is_empty() && title.is_some()) || needs_enclosed_destination(&url) {
            let mark = self.enter("destinationLiteral");
            let url_before = value.clone();
            value.push('<');
            value.push_str(&self.safe(&url, &url_before, ">", &[]));
            value.push('>');
            self.exit_to(mark);
        } else {
            let mark = self.enter("destinationRaw");
            let url_before = value.clone();
            let url_after = if title.is_some() { " " } else { ")" };
            value.push_str(&self.safe(&url, &url_before, url_after, &[]));
            self.exit_to(mark);
        }
        if let Some(title) = &title
            && !title.is_empty()
        {
            let mark = self.enter_static(if quote == '"' {
                "titleQuote"
            } else {
                "titleApostrophe"
            });
            value.push(' ');
            value.push(quote);
            let title_before = value.clone();
            value.push_str(&self.safe(title, &title_before, &quote.to_string(), &[]));
            value.push(quote);
            self.exit_to(mark);
        }
        value.push(')');
        self.exit_to(outer);
        value
    }
}

impl Writer {
    pub(super) fn definition(&mut self, node: &Node) -> String {
        let (identifier, label, url, title) = match &node.kind {
            Kind::Definition {
                identifier,
                label,
                url,
                title,
            } => (identifier, label, url, title),
            _ => unreachable!(),
        };
        let quote = self.opts.quote;
        let outer = self.enter("definition");
        let label_mark = self.enter("label");
        let id = self.safe(&association_id(identifier, label), "[", "]", &[]);
        self.exit_to(label_mark);
        let mut value = format!("[{id}]: ");
        if url.is_empty() || needs_enclosed_destination(url) {
            let mark = self.enter("destinationLiteral");
            let before = value.clone();
            value.push('<');
            value.push_str(&self.safe(url, &before, ">", &[]));
            value.push('>');
            self.exit_to(mark);
        } else {
            let mark = self.enter("destinationRaw");
            let before = value.clone();
            let after = if title.is_some() { " " } else { "\n" };
            value.push_str(&self.safe(url, &before, after, &[]));
            self.exit_to(mark);
        }
        if let Some(title) = title {
            let mark = self.enter_static(if quote == '"' {
                "titleQuote"
            } else {
                "titleApostrophe"
            });
            value.push(' ');
            value.push(quote);
            let before = value.clone();
            value.push_str(&self.safe(title, &before, &quote.to_string(), &[]));
            value.push(quote);
            self.exit_to(mark);
        }
        self.exit_to(outer);
        value
    }

    pub(super) fn link_reference(&mut self, node: &Node) -> String {
        let (identifier, label, ref_type) = match &node.kind {
            Kind::LinkReference {
                identifier,
                label,
                ref_type,
            } => (identifier, label, *ref_type),
            _ => unreachable!(),
        };
        let outer = self.enter("reference");
        let label_mark = self.enter("label");
        let text = self.container_phrasing(node, "[", "](");
        self.exit_to(label_mark);
        let association = association_id(identifier, label);
        let value = if (ref_type == RefType::Full && association != to_string(node))
            || ref_type == RefType::Collapsed
        {
            format!("[{text}][{association}]")
        } else {
            format!("[{text}]")
        };
        self.exit_to(outer);
        value
    }

    pub(super) fn image_reference(&mut self, node: &Node) -> String {
        let (identifier, label, alt, ref_type) = match &node.kind {
            Kind::ImageReference {
                identifier,
                label,
                alt,
                ref_type,
            } => (identifier, label, alt, *ref_type),
            _ => unreachable!(),
        };
        let outer = self.enter("image");
        let reference_mark = self.enter("reference");
        let label_mark = self.enter("label");
        let alt_node = Node::with_children(Kind::Root, vec![Node::text(alt.clone())]);
        let text = self.container_phrasing(&alt_node, "![", "](");
        self.exit_to(label_mark);
        self.exit_to(reference_mark);
        let association = association_id(identifier, label);
        let value = if (ref_type == RefType::Full && association != *alt)
            || ref_type == RefType::Collapsed
        {
            format!("![{text}][{association}]")
        } else {
            format!("![{text}]")
        };
        self.exit_to(outer);
        value
    }
}

impl Writer {
    pub(super) fn table(&mut self, node: &Node) -> String {
        let mark = self.enter("table");
        let mut matrix: Vec<Vec<String>> = node
            .children
            .iter()
            .map(|row| self.table_row_data(row))
            .collect();
        self.exit_to(mark);
        let align = match &node.kind {
            Kind::Table { align } => align.clone(),
            _ => Vec::new(),
        };
        let columns = if align.is_empty() {
            matrix.iter().map(Vec::len).max().unwrap_or(0)
        } else {
            align.len()
        };
        if let Some(head) = matrix.first_mut() {
            while head.len() < columns {
                head.push(String::new());
            }
        }
        super::tree::markdown_table(&matrix, &align)
    }

    pub(super) fn table_row_data(&mut self, row: &Node) -> Vec<String> {
        let mark = self.enter("tableRow");
        let cells = row
            .children
            .iter()
            .map(|cell| self.table_cell(cell, "|", "|"))
            .collect();
        self.exit_to(mark);
        cells
    }

    pub(super) fn table_cell(&mut self, node: &Node, _before: &str, _after: &str) -> String {
        let a = self.enter("tableCell");
        let b = self.enter("phrasing");
        let value = self.container_phrasing(node, "|", "|");
        self.exit_to(b);
        self.exit_to(a);
        value
    }
}
