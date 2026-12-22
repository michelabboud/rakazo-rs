//! Teams inbound text conversion (MSG-30 V3): the
//! adapter's HTML-to-markdown rewrite, its plain-text
//! fallback, and the incoming-budget port from the
//! chat SDK's format converter.

use super::DecodeBudget;
use crate::messaging_format::tree::{Kind, Node, parse_markdown, plain_text, utf16_len};

const MAX_PARSE_LENGTH: usize = 16_384;
const MAX_EMPHASIS_MARKERS: usize = 2_048;
const MAX_CLOSING_BRACKETS: usize = 128;
const MAX_ANGLE_BRACKETS: usize = 512;
const MAX_WWW_AUTOLINKS: usize = 8;
const MAX_CONTAINER_MARKERS: usize = 32;

/// The delivered text (V3): the converter budget keeps
/// the plain fallback, the per-webhook markdown budget
/// keeps the raw text, otherwise the markdown parse's
/// plain text with link targets shown.
pub(super) fn teams_message_text(raw: &str, budget: &mut DecodeBudget) -> String {
    let markdown = html_to_markdown(raw);
    if exceeds_converter_budget(raw, &markdown) {
        return html_to_plain_text(raw);
    }
    if !budget.charge(raw) {
        return raw.to_owned();
    }
    match parse_markdown(&markdown) {
        Ok(tree) => plain_text_with_links(&tree),
        Err(_) => html_to_plain_text(raw),
    }
}

/// `plainTextWithLinks` (non-Lark arm): link targets
/// appear when the label does not already show them.
pub(super) fn plain_text_with_links(tree: &Node) -> String {
    plain_text_with_links_added(tree).unwrap_or_else(|| plain_text(tree))
}

/// The link-target rendering when a target was added;
/// `None` when the caller keeps its own message text.
pub(super) fn plain_text_with_links_added(tree: &Node) -> Option<String> {
    let mut transformed = tree.clone();
    let mut added = false;
    render_links(&mut transformed, &mut added);
    added.then(|| plain_text(&transformed))
}

fn render_links(node: &mut Node, added: &mut bool) {
    let replacement = match &node.kind {
        Kind::Link { url, .. } => {
            let label = {
                let root = Node::with_children(Kind::Root, node.children.clone());
                plain_text(&root).trim().to_owned()
            };
            let bare = url
                .strip_prefix("https://")
                .or_else(|| url.strip_prefix("http://"))
                .or_else(|| url.strip_prefix("mailto:"))
                .unwrap_or(url);
            if label.is_empty() {
                *added = true;
                Some(Node::text(url.clone()))
            } else if label == *url
                || label == bare
                || bare.strip_suffix('/').is_some_and(|b| b == label)
            {
                Some(Node::text(label))
            } else {
                *added = true;
                Some(Node::text(format!("{label} ({url})")))
            }
        }
        _ => None,
    };
    if let Some(replacement) = replacement {
        *node = replacement;
        return;
    }
    for child in &mut node.children {
        render_links(child, added);
    }
}

fn exceeds_converter_budget(raw: &str, markdown: &str) -> bool {
    if utf16_len(raw) > MAX_PARSE_LENGTH {
        return true;
    }
    exceeds_super_budget(markdown)
}

fn split_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            lines.push(std::mem::take(&mut current));
        } else if ch == '\n' {
            lines.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    lines.push(current);
    lines
}

fn fence_skip_disabled(markdown: &str) -> bool {
    for line in split_lines(markdown) {
        let trimmed_spaces = line.len() - line.trim_start_matches(' ').len();
        if trimmed_spaces <= 3 && line[trimmed_spaces..].starts_with('<') {
            return true;
        }
        if (1..=3).contains(&trimmed_spaces) {
            let rest = &line[trimmed_spaces..];
            if rest.starts_with("```") || rest.starts_with("~~~") {
                return true;
            }
        }
    }
    false
}

fn fence_opener(line: &str) -> Option<String> {
    let marker_len = if line.starts_with("```") {
        line.chars().take_while(|ch| *ch == '`').count()
    } else if line.starts_with("~~~") {
        line.chars().take_while(|ch| *ch == '~').count()
    } else {
        return None;
    };
    let marker: String = line.chars().take(marker_len).collect();
    if marker.starts_with('`') && line[marker.len()..].contains('`') {
        return None;
    }
    Some(marker)
}

fn closes_fence(line: &str, opener: &str) -> bool {
    let spaces = line.len() - line.trim_start_matches(' ').len();
    if spaces > 3 {
        return false;
    }
    let rest = &line[spaces..];
    let marker_len = rest
        .chars()
        .take_while(|ch| *ch == '`' || *ch == '~')
        .count();
    if marker_len < 3 {
        return false;
    }
    let marker: String = rest.chars().take(marker_len).collect();
    let tail = &rest[marker.len()..];
    if !tail.chars().all(|ch| ch == ' ' || ch == '\t') {
        return false;
    }
    let same_char = opener.chars().next() == marker.chars().next();
    // The fence-close pattern allows one marker run; a
    // run mixing both characters cannot open or close.
    let uniform = marker
        .chars()
        .all(|ch| ch == marker.chars().next().unwrap_or(' '));
    uniform && same_char && marker.len() >= opener.len()
}

fn is_blank_at(chars: &[char], index: usize) -> bool {
    match chars.get(index) {
        None => true,
        Some(' ') | Some('\t') => true,
        Some(_) => false,
    }
}

fn leading_columns(line: &str) -> usize {
    let mut columns = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => columns += 1,
            '\t' => columns += 4 - columns % 4,
            _ => break,
        }
    }
    columns
}

fn count_container_markers(line: &str) -> usize {
    let chars: Vec<char> = line.chars().collect();
    let mut count = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let ch = chars[i];
        if ch == '>' {
            i += 1;
        } else if (ch == '-' || ch == '+' || ch == '*') && is_blank_at(&chars, i + 1) {
            i += 2;
        } else if ch == '[' && chars.get(i + 1) == Some(&'^') {
            let Some(rel_end) = chars[i + 2..].iter().position(|c| *c == ']') else {
                return count;
            };
            let label_end = i + 2 + rel_end;
            if chars.get(label_end + 1) != Some(&':') {
                return count;
            }
            i = label_end + 2;
        } else {
            let mut digits = 0usize;
            while digits < 10 && chars.get(i + digits).is_some_and(|c| c.is_ascii_digit()) {
                digits += 1;
            }
            let delimiter = chars.get(i + digits);
            let delimiter_ok = matches!(delimiter, Some('.') | Some(')'));
            if digits == 0 || digits > 9 || !delimiter_ok || !is_blank_at(&chars, i + digits + 1) {
                return count;
            }
            i += digits + 2;
        }
        count += 1;
    }
    count
}

fn www_autolinks_exceed(line: &str) -> bool {
    for word in line.split_whitespace() {
        let lower = word.to_ascii_lowercase();
        let mut count = 0usize;
        let mut rest = lower.as_str();
        while let Some(at) = rest.find("www.") {
            count += 1;
            if count > MAX_WWW_AUTOLINKS {
                return true;
            }
            rest = &rest[at + 4..];
        }
    }
    false
}

fn exceeds_super_budget(markdown: &str) -> bool {
    if utf16_len(markdown) > MAX_PARSE_LENGTH {
        return true;
    }
    let skip_fences = !fence_skip_disabled(markdown);
    let mut fence: Option<String> = None;
    let (mut emphasis, mut brackets, mut angles) = (0usize, 0usize, 0usize);
    for line in split_lines(markdown) {
        if let Some(opener) = &fence {
            if closes_fence(&line, opener) {
                fence = None;
            }
            continue;
        }
        if skip_fences && let Some(marker) = fence_opener(&line) {
            fence = Some(marker);
            continue;
        }
        let nesting = if line.trim().is_empty() {
            0
        } else {
            count_container_markers(&line) + leading_columns(&line) / 2
        };
        emphasis += line
            .chars()
            .filter(|ch| matches!(ch, '*' | '_' | '~'))
            .count();
        brackets += line.chars().filter(|ch| *ch == ']').count();
        angles += line.chars().filter(|ch| *ch == '<').count();
        if nesting > MAX_CONTAINER_MARKERS
            || emphasis > MAX_EMPHASIS_MARKERS
            || brackets > MAX_CLOSING_BRACKETS
            || angles > MAX_ANGLE_BRACKETS
            || www_autolinks_exceed(&line)
        {
            return true;
        }
    }
    false
}

fn entity_value(name: &str, plain: bool) -> Option<&'static str> {
    match name {
        "lt" => Some("<"),
        "gt" => Some(">"),
        "amp" => Some("&"),
        "quot" => Some("\""),
        "#39" => Some("'"),
        "nbsp" if plain => Some("\u{00A0}"),
        _ => None,
    }
}

/// Entity decoding in one left-to-right pass (the JS
/// global replace never rescans its own output).
fn decode_entities(text: &str, plain: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(semi) = after.find(';') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after[..semi];
        match entity_value(name, plain) {
            Some(value) => out.push_str(value),
            None => out.push_str(&rest[start..=start + semi + 1]),
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    out
}

/// `<at>name</at>` (any case) becomes `@name`.
fn replace_mentions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(start) = find_ascii_ci(rest, "<at>") else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        let Some(lt) = after.find('<') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after[..lt];
        let close = &after[lt..];
        if name.is_empty() || !close.to_ascii_lowercase().starts_with("</at>") {
            out.push_str(&rest[start..start + 4]);
            rest = &rest[start + 4..];
            continue;
        }
        out.push('@');
        out.push_str(name);
        rest = &close[5..];
    }
}

fn find_ascii_ci(text: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() || text.len() < needle.len() {
        return None;
    }
    let window = needle.len();
    (0..=text.len() - window).find(|index| {
        text.is_char_boundary(*index) && text[*index..*index + window].eq_ignore_ascii_case(needle)
    })
}

fn find_ascii_ci_from(text: &str, needle: &str, from: usize) -> Option<usize> {
    let start = text
        .char_indices()
        .map(|(index, _)| index)
        .find(|index| *index >= from)
        .unwrap_or(text.len());
    find_ascii_ci(&text[start..], needle).map(|index| start + index)
}

/// The wrap patterns (`<b>…</b>` and kin): the capture
/// is `[ ^<]+`, the closing tag need not match the
/// opening one.
fn replace_wrapped(text: &str, opens: &[&str], wrap: &dyn Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        // Locate the next `<name>` opening among the candidates.
        let mut best: Option<(usize, usize)> = None;
        for open in opens {
            let needle = format!("<{open}>");
            if let Some(at) = find_ascii_ci(rest, &needle)
                && best.is_none_or(|(best_at, _)| at < best_at)
            {
                best = Some((at, needle.len()));
            }
        }
        let Some((start, open_len)) = best else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..start]);
        let after = &rest[start + open_len..];
        let Some(lt) = after.find('<') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let capture = &after[..lt];
        let close = &after[lt..];
        let matched_close = opens.iter().find_map(|open| {
            let needle = format!("</{open}>");
            close
                .to_ascii_lowercase()
                .starts_with(&needle.to_ascii_lowercase())
                .then_some(needle.len())
        });
        match (capture.is_empty(), matched_close) {
            (false, Some(close_len)) => {
                out.push_str(&wrap(capture));
                rest = &close[close_len..];
            }
            _ => {
                out.push_str(&rest[start..start + open_len]);
                rest = &rest[start + open_len..];
            }
        }
    }
}

/// Tag stripping (the adapter's `replaceTags`): a `<`
/// with no later `>` stays, an empty `<>` stays.
fn replace_tags(text: &str, replace: &dyn Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0usize;
    let mut search_from = 0usize;
    while let Some(start) = text[search_from..].find('<').map(|at| search_from + at) {
        if text[start + 1..].starts_with('>') {
            search_from = start + 2;
            continue;
        }
        let Some(end_rel) = text[start + 2..].find('>') else {
            break;
        };
        let end = start + 2 + end_rel;
        out.push_str(&text[copied..start]);
        out.push_str(&replace(&text[start..=end]));
        copied = end + 1;
        search_from = copied;
    }
    out.push_str(&text[copied..]);
    out
}

fn is_block_tag(tag: &str) -> bool {
    let lower = tag.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix('<') else {
        return false;
    };
    let word_end = |name: &str, text: &str| -> bool {
        text.starts_with(name)
            && text[name.len()..]
                .chars()
                .next()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_')
    };
    if word_end("br", rest) {
        return true;
    }
    let Some(after_slash) = rest.strip_prefix('/') else {
        return false;
    };
    [
        "p",
        "div",
        "li",
        "tr",
        "blockquote",
        "pre",
        "table",
        "ul",
        "ol",
    ]
    .iter()
    .any(|name| word_end(name, after_slash))
        || ['1', '2', '3', '4', '5', '6']
            .iter()
            .any(|digit| word_end(&format!("h{digit}"), after_slash))
}

fn trim_newlines(text: &str) -> &str {
    text.trim_matches('\n')
}

fn html_to_plain_text(raw: &str) -> String {
    let with_mentions = replace_mentions(raw);
    let stripped = replace_tags(&with_mentions, &|tag: &str| {
        if is_block_tag(tag) {
            "\n".to_owned()
        } else {
            String::new()
        }
    });
    let decoded = decode_entities(&stripped, true);
    let collapsed = collapse_newlines(&decoded);
    trim_newlines(&collapsed).to_owned()
}

fn collapse_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '\n' {
            run += 1;
            if run <= 2 {
                out.push(ch);
            }
        } else {
            run = 0;
            out.push(ch);
        }
    }
    out
}

struct Href {
    start: usize,
    quote: usize,
    tag_end: usize,
    text_end: usize,
}

fn next_from(text: &str, ch: char, from: usize) -> Option<usize> {
    text[from.min(text.len())..].find(ch).map(|at| from + at)
}

fn closed_hrefs(html: &str) -> Vec<Href> {
    let mut hrefs = Vec::new();
    let mut from = 0usize;
    while let Some(start) = find_ascii_ci_from(html, "href=\"", from) {
        from = start + 6;
        let value_start = start + 6;
        let Some(quote) = next_from(html, '"', value_start) else {
            continue;
        };
        if quote <= value_start {
            continue;
        }
        let Some(tag_end) = next_from(html, '>', quote + 1) else {
            continue;
        };
        let text_end = match next_from(html, '<', tag_end + 1) {
            Some(at) => at,
            None => continue,
        };
        if text_end <= tag_end + 1 {
            continue;
        }
        if html[text_end..].len() >= 4 && html[text_end..text_end + 4].eq_ignore_ascii_case("</a>")
        {
            hrefs.push(Href {
                start,
                quote,
                tag_end,
                text_end,
            });
        }
    }
    hrefs
}

fn replace_links(html: &str) -> String {
    let hrefs = closed_hrefs(html);
    if hrefs.is_empty() {
        return html.to_owned();
    }
    let mut result = String::with_capacity(html.len());
    let mut copied = 0usize;
    let mut candidates = 0usize;
    let mut from = 0usize;
    while let Some(start) = find_ascii_ci_from(html, "<a", from) {
        from = start + 2;
        if start < copied {
            continue;
        }
        let Some(tag_end) = next_from(html, '>', start + 2) else {
            break;
        };
        while candidates < hrefs.len() && hrefs[candidates].start + 6 <= tag_end {
            candidates += 1;
        }
        if candidates == 0 {
            continue;
        }
        let href = &hrefs[candidates - 1];
        if href.start < start + 3 {
            continue;
        }
        let text = &html[href.tag_end + 1..href.text_end];
        let url = &html[href.start + 6..href.quote];
        result.push_str(&html[copied..start]);
        result.push_str(&format!("[{text}]({url})"));
        copied = href.text_end + 4;
    }
    result.push_str(&html[copied..]);
    result
}

fn html_to_markdown(raw: &str) -> String {
    let mut text = replace_mentions(raw);
    text = replace_wrapped(&text, &["b", "strong"], &|cap: &str| format!("**{cap}**"));
    text = replace_wrapped(&text, &["i", "em"], &|cap: &str| format!("_{cap}_"));
    text = replace_wrapped(&text, &["s", "strike"], &|cap: &str| format!("~~{cap}~~"));
    text = replace_links(&text);
    text = replace_wrapped(&text, &["code"], &|cap: &str| format!("`{cap}`"));
    text = replace_wrapped(&text, &["pre"], &|cap: &str| format!("```\n{cap}\n```"));
    text = replace_tags(&text, &|_| String::new());
    decode_entities(&text, false)
}
