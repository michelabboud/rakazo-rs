//! Markdown to one plain line (TS
//! `plainTextFromMarkdown`, plus `decodeHtmlEntities`):
//! previews and notification bodies. Hand-written
//! scanners mirror the TS steps in order; indexes are
//! chars where TS uses UTF-16 units (the private-use
//! payload mark is one char in both).

const PAYLOAD_MARK: char = '\u{E000}';
const MARK_TOKEN: &str = "\u{E000}0\u{E000}";
/// Default source cap (TS `MAX_PREVIEW_SOURCE`).
pub const MAX_PREVIEW_SOURCE: usize = 4_096;

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Truncate by UTF-16 units without splitting a pair
/// (TS `truncatePlainText`/`textBoundary`).
fn truncate_units(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    if end > 0 {
        let before = units[end - 1];
        let after = units[end];
        if (0xD800..=0xDBFF).contains(&before) && (0xDC00..=0xDFFF).contains(&after) {
            end -= 1;
        }
    }
    String::from_utf16_lossy(&units[..end])
}

/// TS `decodeHtmlEntities`: six named entities and
/// numeric references, case-insensitive; zero,
/// surrogates and points past U+10FFFF become U+FFFD.
pub fn decode_html_entities(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let chars: Vec<char> = value.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '&'
            && let Some((replacement, consumed)) = match_entity(&chars[i..])
        {
            out.push_str(&replacement);
            i += consumed;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn match_entity(chars: &[char]) -> Option<(String, usize)> {
    // chars[0] == '&'; find the closing ';' within the entity shapes.
    let mut j = 1;
    while j < chars.len() && j <= 12 && chars[j] != ';' {
        j += 1;
    }
    if j >= chars.len() || chars[j] != ';' || j == 1 {
        return None;
    }
    let body: String = chars[1..j].iter().collect();
    let lower = body.to_lowercase();
    let named: Option<&str> = match lower.as_str() {
        "amp" => Some("&"),
        "apos" => Some("'"),
        "gt" => Some(">"),
        "lt" => Some("<"),
        "nbsp" => Some("\u{00A0}"),
        "quot" => Some("\""),
        _ => None,
    };
    if let Some(named) = named {
        return Some((named.to_owned(), j + 1));
    }
    if let Some(rest) = lower.strip_prefix('#') {
        let (digits, radix) = match rest.strip_prefix('x') {
            Some(hex) => (hex, 16),
            None => (rest, 10),
        };
        if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
            return None;
        }
        let point = u32::from_str_radix(digits, radix).unwrap_or(0x110000);
        let invalid = point == 0 || point > 0x10FFFF || (0xD800..=0xDFFF).contains(&point);
        return Some((
            if invalid {
                "\u{FFFD}".to_owned()
            } else {
                char::from_u32(point).unwrap_or('\u{FFFD}').to_string()
            },
            j + 1,
        ));
    }
    None
}

struct Stash {
    payloads: Vec<String>,
}

impl Stash {
    fn new() -> Self {
        Self {
            payloads: vec![PAYLOAD_MARK.to_string()],
        }
    }

    fn restore(&self, text: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == PAYLOAD_MARK {
                let mut j = i + 1;
                let mut digits = String::new();
                while j < chars.len() && chars[j].is_ascii_digit() {
                    digits.push(chars[j]);
                    j += 1;
                }
                if !digits.is_empty() && j < chars.len() && chars[j] == PAYLOAD_MARK {
                    let index: usize = digits.parse().unwrap_or(usize::MAX);
                    let payload = self.payloads.get(index).cloned().unwrap_or_default();
                    out.push_str(&self.restore(&payload));
                    i = j + 1;
                    continue;
                }
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    }

    fn stash(&mut self, payload: &str) -> String {
        let cleaned = payload.replace(PAYLOAD_MARK, MARK_TOKEN);
        self.payloads.push(cleaned);
        format!("{PAYLOAD_MARK}{}{PAYLOAD_MARK}", self.payloads.len() - 1)
    }
}

fn bounded_source(markdown: &str, max_source: usize) -> (String, bool) {
    let normalized = markdown.replace("\r\n", "\n").replace('\r', "\n");
    if utf16_len(&normalized) <= max_source {
        return (normalized, false);
    }
    let body = normalized.trim_start();
    if utf16_len(body) <= max_source {
        return (body.to_owned(), false);
    }
    (truncate_units(body, max_source), true)
}

/// Markdown source to a single plain line (TS
/// `plainTextFromMarkdown`).
pub fn plain_text_from_markdown(markdown: &str) -> String {
    plain_text_from_markdown_with_cap(markdown, MAX_PREVIEW_SOURCE)
}

/// [`plain_text_from_markdown`] with an explicit source cap.
pub fn plain_text_from_markdown_with_cap(markdown: &str, max_source: usize) -> String {
    let mut stash = Stash::new();
    let (source, truncated) = bounded_source(markdown, max_source);
    let mut text = source.replace(PAYLOAD_MARK, MARK_TOKEN);
    text = take_fenced_code(&text, &mut stash, truncated);
    text = strip_heading_closers(&text, truncated);
    text = take_inline_code(&text, &mut stash);
    text = take_escapes(&text, &mut stash);
    text = take_links(&text);
    text = take_autolinks(&text, &mut stash);
    text = crate::markdown_plain_scan::strip_html_tags(&text);
    text = crate::markdown_plain_scan::strip_underscore_emphasis(&text);
    text = crate::markdown_plain_scan::flatten_table_rows(&text);
    text = crate::markdown_plain_scan::strip_marker_only_line(&text);
    text = crate::markdown_plain_scan::strip_delimited(&text, "**");
    text = crate::markdown_plain_scan::strip_delimited(&text, "*");
    text = crate::markdown_plain_scan::strip_tildes(&text);
    text = decode_outside_marks(&text);
    let restored = stash.restore(&text);
    restored.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_outside_marks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut segment = String::new();
    for ch in text.chars() {
        if ch == PAYLOAD_MARK {
            out.push_str(&decode_html_entities(&segment).replace(PAYLOAD_MARK, MARK_TOKEN));
            segment.clear();
            out.push(ch);
        } else {
            segment.push(ch);
        }
    }
    out.push_str(&decode_html_entities(&segment).replace(PAYLOAD_MARK, MARK_TOKEN));
    out
}

fn take_fenced_code(text: &str, stash: &mut Stash, truncated: bool) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let Some((marker, info)) = fence_open(line) else {
            out.push(line.to_owned());
            i += 1;
            continue;
        };
        let fence_char = marker.chars().next().unwrap_or('`');
        if fence_char == '`' && info.contains('`') {
            out.push(line.to_owned());
            i += 1;
            continue;
        }
        let mut body: Vec<&str> = Vec::new();
        let mut closed = false;
        let mut saw_closer = false;
        let mut j = i + 1;
        while j < lines.len() {
            if let Some((close_marker, close_info)) = fence_open(lines[j])
                && close_info.trim().is_empty()
            {
                saw_closer = true;
                if close_marker.starts_with(fence_char)
                    && close_marker.chars().count() >= marker.chars().count()
                {
                    closed = true;
                    break;
                }
            }
            body.push(lines[j]);
            j += 1;
        }
        if !closed {
            if truncated && j == lines.len() {
                let joined = body.join("\n");
                out.push(stash.stash(&joined));
                break;
            }
            out.push(line.to_owned());
            if !saw_closer {
                for rest in &lines[i + 1..] {
                    out.push(rest.to_string());
                }
                break;
            }
            i += 1;
            continue;
        }
        let joined = body.join("\n");
        out.push(stash.stash(&joined));
        i = j + 1;
    }
    out.join("\n")
}

/// `^ {0,3}(`{3,}|~{3,})(.*)$` → (marker, info).
fn fence_open(line: &str) -> Option<(String, String)> {
    let mut chars = line.chars().peekable();
    let mut spaces = 0;
    while chars.peek() == Some(&' ') {
        chars.next();
        spaces += 1;
    }
    if spaces > 3 {
        return None;
    }
    let first = *chars.peek()?;
    if first != '`' && first != '~' {
        return None;
    }
    let mut marker = String::new();
    while chars.peek() == Some(&first) {
        marker.push(chars.next().unwrap());
    }
    if marker.chars().count() < 3 {
        return None;
    }
    Some((marker, chars.collect()))
}

fn strip_heading_closers(text: &str, truncated: bool) -> String {
    let total: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut char_pos = 0usize;
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let line_start = char_pos;
        char_pos += line.chars().count() + 1;
        out.push_str(&strip_heading_closer_line(
            line,
            truncated && line_start + line.chars().count() == total.len(),
        ));
    }
    out
}

fn strip_heading_closer_line(line: &str, at_end: bool) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() && chars[i] == ' ' && i < 3 {
        i += 1;
    }
    if i >= chars.len() || chars[i] != '#' {
        return line.to_owned();
    }
    let hash_start = i;
    while i < chars.len() && chars[i] == '#' {
        i += 1;
    }
    if i - hash_start > 6 || i >= chars.len() || (chars[i] != ' ' && chars[i] != '\t') {
        return line.to_owned();
    }
    if at_end {
        return line.to_owned();
    }
    // Trailing `[ \t]#+[ \t]*$` after the heading run.
    let mut end = chars.len();
    while end > i && (chars[end - 1] == ' ' || chars[end - 1] == '\t') {
        end -= 1;
    }
    let hash_end = end;
    while end > i && chars[end - 1] == '#' {
        end -= 1;
    }
    if end == hash_end || end <= i || (chars[end - 1] != ' ' && chars[end - 1] != '\t') {
        return line.to_owned();
    }
    let mut result: String = chars[..end].iter().collect();
    result.push(' ');
    result
}

fn take_inline_code(text: &str, stash: &mut Stash) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '`' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let mut n = 0;
        while i + n < chars.len() && chars[i + n] == '`' {
            n += 1;
        }
        let close = find_inline_code_close(&chars, i + n, n);
        if close == usize::MAX {
            out.extend(std::iter::repeat_n('`', n));
            i += n;
            continue;
        }
        let inner: String = chars[i + n..close].iter().collect();
        out.push_str(&stash.stash(&inner));
        i = close + n;
    }
    out
}

fn find_inline_code_close(chars: &[char], from: usize, n: usize) -> usize {
    let mut i = from;
    while i < chars.len() {
        if chars[i] != '`' {
            i += 1;
            continue;
        }
        let mut m = 0;
        while i + m < chars.len() && chars[i + m] == '`' {
            m += 1;
        }
        if m == n {
            return i;
        }
        i += m;
    }
    usize::MAX
}

fn take_escapes(text: &str, stash: &mut Stash) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && is_ascii_punct(chars[i + 1]) {
            out.push_str(&stash.stash(&chars[i + 1].to_string()));
            i += 2;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn is_ascii_punct(ch: char) -> bool {
    matches!(
        ch,
        '!' | '"'
            | '#'
            | '$'
            | '%'
            | '&'
            | '\''
            | '('
            | ')'
            | '*'
            | '+'
            | ','
            | '-'
            | '.'
            | '/'
            | ':'
            | ';'
            | '<'
            | '='
            | '>'
            | '?'
            | '@'
            | '['
            | '\\'
            | ']'
            | '^'
            | '_'
            | '`'
            | '{'
            | '|'
            | '}'
            | '~'
    )
}

fn closer_map(chars: &[char], open: char, close: char) -> Vec<Option<usize>> {
    let mut close_at: Vec<Option<usize>> = vec![None; chars.len()];
    let mut stack: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if chars[i] == open {
            stack.push(i);
        } else if chars[i] == close
            && let Some(start) = stack.pop()
        {
            close_at[start] = Some(i);
        }
        i += 1;
    }
    close_at
}

fn take_links(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let close_bracket = closer_map(&chars, '[', ']');
    let close_paren = closer_map(&chars, '(', ')');
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let image = chars[i] == '!' && i + 1 < chars.len() && chars[i + 1] == '[';
        if image || chars[i] == '[' {
            let open = if image { i + 1 } else { i };
            if let Some(label_end) = close_bracket.get(open).copied().flatten()
                && label_end + 1 < chars.len()
                && chars[label_end + 1] == '('
                && let Some(dest_end) = close_paren.get(label_end + 1).copied().flatten()
            {
                out.extend(&chars[open + 1..label_end]);
                i = dest_end + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn take_autolinks(text: &str, stash: &mut Stash) -> String {
    let text = take_autolink_scheme(text, stash);
    take_autolink_email(&text, stash)
}

fn take_autolink_scheme(text: &str, stash: &mut Stash) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '<'
            && let Some((url, end)) = match_scheme_autolink(&chars, i)
        {
            let restored = stash.restore(&url);
            out.push_str(&stash.stash(&restored));
            i = end + 1;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// `<[A-Za-z][A-Za-z0-9+.-]{1,31}:[^<>\s]*>` at `start`.
fn match_scheme_autolink(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut i = start + 1;
    if i >= chars.len() || !chars[i].is_ascii_alphabetic() {
        return None;
    }
    i += 1;
    let scheme_start_extra = i;
    while i < chars.len()
        && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '+' | '.' | '-'))
    {
        i += 1;
    }
    let extra = i - scheme_start_extra;
    if !(1..=31).contains(&extra) || i >= chars.len() || chars[i] != ':' {
        return None;
    }
    i += 1;
    let url_start = start + 1;
    while i < chars.len() && chars[i] != '<' && chars[i] != '>' && !chars[i].is_whitespace() {
        i += 1;
    }
    if i >= chars.len() || chars[i] != '>' {
        return None;
    }
    Some((chars[url_start..i].iter().collect(), i))
}

fn take_autolink_email(text: &str, stash: &mut Stash) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '<'
            && let Some((email, end)) = match_email_autolink(&chars, i)
        {
            let restored = stash.restore(&email);
            out.push_str(&stash.stash(&restored));
            i = end + 1;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// `<[^<>\s]+@[^<>\s]+\.[^<>\s]+>` at `start`.
fn match_email_autolink(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut i = start + 1;
    let content_start = i;
    while i < chars.len() && chars[i] != '>' {
        if chars[i] == '<' || chars[i].is_whitespace() {
            return None;
        }
        i += 1;
    }
    if i >= chars.len() || i == content_start {
        return None;
    }
    let content = &chars[content_start..i];
    for (at, ch) in content.iter().enumerate() {
        if *ch != '@' || at == 0 {
            continue;
        }
        if content[at + 1..].contains(&'.') && content.last().is_some_and(|c| *c != '.') {
            return Some((content.iter().collect(), i));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_cases() {
        let cases: [(&str, &str); 14] = [
            ("Hello **world**", "Hello world"),
            ("a [link](https://x.test) here", "a link here"),
            ("run `cargo test` now", "run cargo test now"),
            ("fish &amp; chips &#38; peas", "fish & chips & peas"),
            ("# Title ##", "Title"),
            ("snake_case_name stays", "snake_case_name stays"),
            ("some _emphasis_ here", "some emphasis here"),
            ("- [ ] task done", "task done"),
            ("![alt text](img.png) caption", "alt text caption"),
            ("| a | b |\n|---|---|\n| 1 | 2 |", "a, b 1, 2"),
            ("escape \\*star\\*", "escape *star*"),
            ("2 * y * 3", "2 * y * 3"),
            ("visit <https://x.test/a> now", "visit https://x.test/a now"),
            ("multi\n\nline **bold**", "multi line bold"),
        ];
        for (source, expected) in cases {
            assert_eq!(plain_text_from_markdown(source), expected, "{source:?}");
        }
    }

    #[test]
    fn entities_match_ts() {
        assert_eq!(decode_html_entities("&LT;x&gt;"), "<x>");
        assert_eq!(decode_html_entities("&#x1F600;"), "😀");
        assert_eq!(
            decode_html_entities("&#0;&#xD800;&#x110000;"),
            "\u{FFFD}\u{FFFD}\u{FFFD}"
        );
        assert_eq!(decode_html_entities("&unknown;"), "&unknown;");
    }
}
