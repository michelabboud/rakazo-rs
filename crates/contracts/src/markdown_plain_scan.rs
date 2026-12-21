//! Markdown scanner passes (MSG-22 split of
//! `markdown_plain`): HTML tags, tables, emphasis.

/// Matching `>` for a tag at `<` (TS `htmlTagClose`):
/// comments end at `-->`, quoted `>`s are skipped.
fn html_tag_close(chars: &[char], open: usize) -> Option<usize> {
    let rest: String = chars[open..].iter().collect();
    if let Some(after_comment) = rest.strip_prefix("<!--") {
        if let Some(at) = after_comment.find("-->") {
            let byte_pos = 4 + at + 2;
            return Some(open + rest[..=byte_pos].chars().count());
        }
        return Some(chars.len() - 1);
    }
    let mut quote: Option<char> = None;
    let mut gt_in_open_quote: Option<usize> = None;
    let mut i = open + 1;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            if ch == q {
                quote = None;
                gt_in_open_quote = None;
            } else if ch == '>' && gt_in_open_quote.is_none() {
                gt_in_open_quote = Some(i);
            }
            i += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            i += 1;
            continue;
        }
        if ch == '>' {
            return Some(i);
        }
        i += 1;
    }
    if let Some(at) = gt_in_open_quote {
        return Some(at);
    }
    if quote.is_some() && chars.len() > open + 1 {
        return Some(chars.len() - 1);
    }
    None
}

/// Whether a `<` at `at` opens a tag (TS `isHtmlTagStart`):
/// `!`, `?`, or a tag name then `/`, `>`, whitespace plus
/// attribute-like content.
fn is_html_tag_start(chars: &[char], at: usize) -> bool {
    let mut i = at + 1;
    if i >= chars.len() {
        return false;
    }
    if chars[i] == '!' || chars[i] == '?' {
        return true;
    }
    if chars[i] == '/' {
        i += 1;
    }
    if i >= chars.len() || !chars[i].is_ascii_alphabetic() {
        return false;
    }
    while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '-') {
        i += 1;
    }
    if i >= chars.len() {
        return false;
    }
    if chars[i] == '/' || chars[i] == '>' {
        return true;
    }
    if !chars[i].is_whitespace() {
        return false;
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    if i >= chars.len() {
        return true; // whitespace then end: the regex's \s+ then $ branch
    }
    if chars[i] == '/' || chars[i] == '>' {
        return true;
    }
    if !(chars[i].is_ascii_alphabetic() || chars[i] == '_' || chars[i] == ':' || chars[i] == '@') {
        return false;
    }
    while i < chars.len()
        && !chars[i].is_whitespace()
        && !matches!(chars[i], '"' | '\'' | '<' | '>' | '/' | '=' | '&')
    {
        i += 1;
    }
    i >= chars.len() || chars[i].is_whitespace() || matches!(chars[i], '=' | '/' | '>')
}

pub(crate) fn strip_html_tags(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '<'
            && is_html_tag_start(&chars, i)
            && let Some(close) = html_tag_close(&chars, i)
        {
            out.push(' ');
            i = close + 1;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric()
}

/// TS `stripUnderscoreEmphasis`: pair `_` runs once with
/// CommonMark flanking (a closer is not followed by a word
/// char and is preceded by non-space; an opener is not
/// preceded by a word char and is followed by non-space);
/// a newline clears pending openers.
pub(crate) fn strip_underscore_emphasis(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    #[derive(Clone)]
    struct Delimiter {
        start: usize,
        end: usize,
        removed: usize,
    }
    let mut delimiters: Vec<Delimiter> = Vec::new();
    let mut openers: Vec<usize> = Vec::new();
    let mut previous_end = 0usize;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '_' {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && chars[i] == '_' {
            i += 1;
        }
        let end = i;
        if chars[previous_end..start].contains(&'\n') {
            openers.clear();
        }
        previous_end = end;
        let before: Option<char> = if start > 0 {
            Some(chars[start - 1])
        } else {
            None
        };
        let after: Option<char> = chars.get(end).copied();
        let can_close =
            after.is_none_or(|c| !is_word_char(c)) && before.is_some_and(|c| !c.is_whitespace());
        let index = delimiters.len();
        delimiters.push(Delimiter {
            start,
            end,
            removed: 0,
        });
        let mut remaining = end - start;
        while can_close && remaining > 0 && !openers.is_empty() {
            let opener_index = *openers.last().unwrap();
            let available = {
                let opener = &delimiters[opener_index];
                opener.end - opener.start - opener.removed
            };
            let paired = available.min(remaining);
            delimiters[opener_index].removed += paired;
            delimiters[index].removed += paired;
            remaining -= paired;
            if paired == available {
                openers.pop();
            }
        }
        let opens =
            before.is_none_or(|c| !is_word_char(c)) && after.is_some_and(|c| !c.is_whitespace());
        if remaining > 0 && opens {
            openers.push(index);
        }
    }
    let mut out = String::new();
    let mut from = 0;
    for delimiter in &delimiters {
        if delimiter.removed == 0 {
            continue;
        }
        out.extend(&chars[from..delimiter.start]);
        let left = delimiter.end - delimiter.start - delimiter.removed;
        out.extend(std::iter::repeat_n('_', left));
        from = delimiter.end;
    }
    out.extend(&chars[from..]);
    out
}

fn is_table_separator(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('-') {
        return false;
    }
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or(trimmed.strip_prefix('|').unwrap_or(trimmed));
    inner.split('|').all(|cell| {
        let cell = cell.trim();
        let cell = cell.strip_prefix(':').unwrap_or(cell);
        let cell = cell.strip_suffix(':').unwrap_or(cell);
        !cell.is_empty() && cell.chars().all(|c| c == '-')
    })
}

fn strip_line_marker(line: &str) -> String {
    let mut rest = line;
    // Heading: ≤3 spaces, 1..6 '#', then whitespace.
    {
        let chars: Vec<char> = rest.chars().collect();
        let mut i = 0;
        while i < chars.len() && chars[i] == ' ' && i < 3 {
            i += 1;
        }
        if i < chars.len() && chars[i] == '#' {
            let start = i;
            while i < chars.len() && chars[i] == '#' {
                i += 1;
            }
            if i - start <= 6 && i < chars.len() && chars[i].is_whitespace() {
                let byte_at = char_byte_index(rest, i);
                rest = &rest[byte_at..];
            }
        }
    }
    // Quote: '>' plus one optional space.
    {
        let trimmed = rest.trim_start_matches([' ', '\t']);
        if let Some(after) = trimmed.strip_prefix('>') {
            let after = after.strip_prefix(' ').unwrap_or(after);
            rest = after;
        }
    }
    // Task/list bullets.
    rest = strip_list_marker(rest, false);
    rest = strip_list_marker(rest, true);
    if is_thematic_break(rest) {
        String::new()
    } else {
        rest.to_owned()
    }
}

fn char_byte_index(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map(|(at, _)| at)
        .unwrap_or(text.len())
}

fn strip_list_marker(rest: &str, ordered: bool) -> &str {
    let trimmed = rest.trim_start_matches([' ', '\t']);
    let after = if ordered {
        let digits: usize = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            return rest;
        }
        let tail = &trimmed[digits..];
        if !(tail.starts_with('.') || tail.starts_with(')')) {
            return rest;
        }
        &tail[1..]
    } else {
        match trimmed.chars().next() {
            Some('-') | Some('*') | Some('+') => &trimmed[1..],
            _ => return rest,
        }
    };
    if !after.starts_with(|c: char| c.is_whitespace()) {
        return rest;
    }
    let content = after.trim_start_matches(|c: char| c.is_whitespace());
    if let Some(task) = content.strip_prefix('[')
        && matches!(task.chars().next(), Some(' ') | Some('x') | Some('X'))
        && task.chars().nth(1) == Some(']')
    {
        let after_task = &task[2..];
        if after_task.is_empty() || after_task.starts_with(|c: char| c.is_whitespace()) {
            return after_task.trim_start_matches(|c: char| c.is_whitespace());
        }
    }
    content
}

fn is_thematic_break(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 3
        && trimmed.chars().all(|c| matches!(c, '-' | '_' | '*'))
        && trimmed
            .chars()
            .next()
            .is_some_and(|first| trimmed.chars().all(|c| c == first))
}

fn table_row_cells(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let bytes: Vec<char> = trimmed.chars().collect();
    let mut first = 0;
    while first < bytes.len() && bytes[first].is_whitespace() {
        first += 1;
    }
    if first >= bytes.len() || bytes[first] != '|' {
        return None;
    }
    let mut last = bytes.len();
    while last > first && bytes[last - 1].is_whitespace() {
        last -= 1;
    }
    if last <= first + 1 || bytes[last - 1] != '|' {
        return None;
    }
    let inner: String = bytes[first + 1..last - 1].iter().collect();
    if inner.is_empty() {
        return None;
    }
    Some(
        inner
            .split('|')
            .map(|cell| cell.trim())
            .filter(|cell| !cell.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
    )
}

fn has_table_row_shape(line: &str) -> bool {
    table_row_cells(line).is_some()
}

pub(crate) fn flatten_table_rows(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_table = false;
    let mut prev_had_pipe = false;
    let mut prev_flattened = false;
    for raw_line in text.split('\n') {
        let line = strip_line_marker(raw_line);
        if line != raw_line {
            in_table = false;
            prev_had_pipe = false;
            prev_flattened = false;
            if !is_table_separator(&line) {
                out.push(table_row_cells(&line).unwrap_or(line));
            }
            continue;
        }
        if !line.contains('|') {
            in_table = false;
            prev_had_pipe = false;
            prev_flattened = false;
            out.push(line);
            continue;
        }
        if in_table {
            out.push(table_row_cells(&line).unwrap_or_else(|| {
                line.split('|')
                    .map(|cell| cell.trim())
                    .filter(|cell| !cell.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            }));
            prev_had_pipe = true;
            prev_flattened = true;
            continue;
        }
        if is_table_separator(&line) {
            if prev_had_pipe {
                in_table = true;
                if !prev_flattened {
                    let last = out.pop().unwrap_or_default();
                    out.push(
                        last.split('|')
                            .map(|cell| cell.trim())
                            .filter(|cell| !cell.is_empty())
                            .collect::<Vec<_>>()
                            .join(", "),
                    );
                }
            }
            continue;
        }
        if has_table_row_shape(&line) {
            out.push(table_row_cells(&line).unwrap_or_default());
            prev_flattened = true;
        } else {
            out.push(line);
            prev_flattened = false;
        }
        prev_had_pipe = true;
    }
    out.join("\n")
}

/// The whole-text empty marker-pair line (TS has no `m`
/// flag, so only a text that is nothing but the pair).
pub(crate) fn strip_marker_only_line(text: &str) -> String {
    let trimmed = text.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    let i = 0;
    let marker = |chars: &[char], mut i: usize, double: bool| -> Option<usize> {
        if double {
            if !(i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*') {
                return None;
            }
            i += 2;
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
                Some(i + 2)
            } else {
                None
            }
        } else {
            if i >= chars.len() || chars[i] != '*' {
                return None;
            }
            i += 1;
            let mut saw_space = false;
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
                saw_space = true;
            }
            if saw_space && i < chars.len() && chars[i] == '*' {
                Some(i + 1)
            } else {
                None
            }
        }
    };
    if marker(&chars, 0, true) == Some(chars.len()) || marker(&chars, 0, false) == Some(chars.len())
    {
        let _ = i;
        return String::new();
    }
    text.to_owned()
}

/// `(**)(?=\S)(.*?\S)\1` / `(\*)(?=\S)([^*\n]*[^*\s])\1` global strips.
pub(crate) fn strip_delimited(text: &str, markers: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let width = markers.chars().count();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i..].starts_with(&markers.chars().collect::<Vec<_>>()[..])
            && i + width < chars.len()
            && !chars[i + width].is_whitespace()
            && let Some(close) = find_delimited_close(&chars, i + width, markers, width)
        {
            out.extend(&chars[i + width..close]);
            i = close + width;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out.into_iter().collect()
}

fn find_delimited_close(chars: &[char], from: usize, markers: &str, width: usize) -> Option<usize> {
    let marker_chars: Vec<char> = markers.chars().collect();
    let mut close = from;
    while close + width <= chars.len() {
        if &chars[close..close + width] == marker_chars.as_slice()
            && close > from
            && !chars[close - 1].is_whitespace()
        {
            if width == 1 && chars[from..close].contains(&'\n') {
                return None;
            }
            return Some(close);
        }
        if width == 1 && chars[close] == '\n' {
            return None;
        }
        close += 1;
    }
    None
}

/// `~~(.*?)~~` per line (`.` does not cross lines).
pub(crate) fn strip_tildes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if i + 1 < chars.len()
                && chars[i] == '~'
                && chars[i + 1] == '~'
                && let Some(close) =
                    (i + 2..chars.len() - 1).find(|&at| chars[at] == '~' && chars[at + 1] == '~')
            {
                out.extend(&chars[i + 2..close]);
                i = close + 2;
                continue;
            }
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}
