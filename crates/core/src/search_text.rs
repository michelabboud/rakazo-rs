//! Space-search text helpers (ACC-11): SQL wildcard escaping,
//! literal query matching, link extraction and snippets. Offsets
//! are UTF-16 units, like the TS originals.
//! TS sources: packages/core/src/primitives/search.ts,
//! packages/core/src/messages/markdown-plain.ts (`textBoundary`,
//! `truncatePlainText`), packages/core/src/primitives/
//! slice-well-formed.ts, packages/core/src/bots/display-name.ts
//! (`displayName` for the conversation snippets).

use std::collections::HashSet;

use rakazo_contracts::threads_search::SEARCH_QUERY_MAX_LENGTH;

/// Default snippet budget in UTF-16 units (TS `maxLen = 120`).
pub const SNIPPET_MAX_LEN: usize = 120;

fn utf16_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn from_units(units: &[u16]) -> String {
    String::from_utf16(units).unwrap_or_else(|_| String::from_utf16_lossy(units))
}

fn ascii_lower(unit: u16) -> u16 {
    if (0x41..=0x5A).contains(&unit) {
        unit + 0x20
    } else {
        unit
    }
}

/// JavaScript `\s` on one UTF-16 code unit.
fn is_js_whitespace(unit: u16) -> bool {
    matches!(unit, 0x09..=0x0D | 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF)
}

/// TS `truncatePlainText`'s boundary: back off one unit when the cut
/// would split a surrogate pair.
fn text_boundary(units: &[u16], offset: usize) -> usize {
    if offset == 0 || offset >= units.len() {
        return offset;
    }
    let before = units[offset - 1];
    let after = units[offset];
    if (0xD800..=0xDBFF).contains(&before) && (0xDC00..=0xDFFF).contains(&after) {
        offset - 1
    } else {
        offset
    }
}

/// TS `truncatePlainText`: shorten without splitting a surrogate pair.
pub fn truncate_plain_text(text: &str, max_chars: usize) -> String {
    let units = utf16_units(text);
    if units.len() <= max_chars {
        return text.to_string();
    }
    let cut = text_boundary(&units, max_chars);
    from_units(&units[..cut])
}

/// TS `sliceWellFormed(value, end)`.
pub fn slice_well_formed(value: &str, end: usize) -> String {
    let units = utf16_units(value);
    if end >= units.len() {
        return value.to_string();
    }
    let cut = text_boundary(&units, end);
    from_units(&units[..cut])
}

/// The exact query after trimming and safely cutting the raw input
/// (TS `normalizeSpaceSearchQuery`).
pub fn normalize_space_search_query(query: &str) -> String {
    slice_well_formed(query.trim(), SEARCH_QUERY_MAX_LENGTH)
}

/// TS `escapeSearchWildcards`: escape the characters a SQL `LIKE`
/// pattern treats as wildcards, so a search matches the typed text.
pub fn escape_search_wildcards(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// TS `escapeJsonSearchWildcards`: escape string content as rendered
/// in JSONB text, then escape SQL LIKE wildcards.
pub fn escape_json_search_wildcards(value: &str) -> String {
    let json = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string());
    let inner = &json[1..json.len().saturating_sub(1)];
    escape_search_wildcards(inner)
}

/// TS `matchesSearchQuery` for one field: case-insensitive literal
/// substring, both sides fully lowercased (Unicode).
pub fn matches_search_query(query: &str, field: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return false;
    }
    field.to_lowercase().contains(&q)
}

/// TS `originalLowercaseOffset`: map an index in the lowercase form
/// back to its original UTF-16 offset (lowercasing can expand `İ`).
fn original_lowercase_offset(text: &str, lower: &str, index: i64) -> i64 {
    if index < 0 || utf16_len(lower) == utf16_len(text) {
        return index;
    }
    let mut lower_offset: i64 = 0;
    let mut original_offset: i64 = 0;
    for ch in text.chars() {
        let lower_length: i64 = ch
            .to_lowercase()
            .map(|c| i64::from(c.len_utf16() as u16))
            .sum();
        if lower_offset + lower_length > index {
            break;
        }
        lower_offset += lower_length;
        original_offset += i64::from(ch.len_utf16() as u16);
    }
    original_offset
}

/// TS `wordStart`: a snippet that would open mid-word opens at the
/// next word instead, when one starts soon enough.
fn word_start(units: &[u16], start: usize, mat: usize) -> usize {
    if start == 0 {
        return start;
    }
    let before = units.get(start - 1).copied();
    let at = units.get(start).copied();
    if before.is_some_and(is_js_whitespace) || at.is_some_and(is_js_whitespace) {
        return start;
    }
    let limit = (start + 15).min(mat);
    match units[start..limit]
        .iter()
        .position(|&unit| is_js_whitespace(unit))
    {
        Some(offset) => start + offset + 1,
        None => start,
    }
}

/// TS `snippetAroundMatch` with its default budget.
pub fn snippet_around_match(text: &str, query: &str) -> String {
    snippet_with_max(text, query, SNIPPET_MAX_LEN)
}

fn snippet_with_max(text: &str, query: &str, max_len: usize) -> String {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return truncate_plain_text(text, max_len);
    }
    let lower = text.to_lowercase();
    let original_index = match lower.find(&q) {
        None => -1,
        Some(byte_index) => {
            let lower_units = utf16_len(&lower[..byte_index]) as i64;
            original_lowercase_offset(text, &lower, lower_units)
        }
    };
    if original_index < 0 {
        return truncate_plain_text(text, max_len);
    }
    let original_index = original_index as usize;
    let units = utf16_units(text);
    let start0 = text_boundary(&units, original_index.saturating_sub(40));
    let start = word_start(&units, start0, original_index);
    let end = text_boundary(&units, (start + max_len).min(units.len()));
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&from_units(&units[start..end]));
    if end < units.len() {
        out.push('…');
    }
    out
}

// Link extraction (TS `extractLinksFromText`). A bare link never
// contains CJK or typographic punctuation, or the quotes and
// guillemets that wrap one; ideographs, kana and hangul stay in the
// link. A right single quote stays too, since it is an apostrophe
// in paths such as O’Connor; `link_url` drops it when it closes a
// left single quote before the link.

fn is_cjk_punctuation(unit: u16) -> bool {
    // 、。 and the range 〈-】 (U+3008..=U+3011), fullwidth （）！，：；？,
    // and ‘“”«».
    matches!(
        unit,
        0x3001
            | 0x3002
            | 0xFF08
            | 0xFF09
            | 0xFF01
            | 0xFF0C
            | 0xFF1A
            | 0xFF1B
            | 0xFF1F
            | 0x2018
            | 0x201C
            | 0x201D
            | 0x00AB
            | 0x00BB
    ) || (0x3008..=0x3011).contains(&unit)
}

fn is_link_first_excluded(unit: u16) -> bool {
    is_js_whitespace(unit)
        || matches!(unit, 0x3C | 0x3E | 0x22 | 0x27 | 0x60 | 0x5D)
        || is_cjk_punctuation(unit)
}

fn is_link_rest_excluded(unit: u16) -> bool {
    is_js_whitespace(unit)
        || matches!(unit, 0x3C | 0x3E | 0x22 | 0x27 | 0x60)
        || is_cjk_punctuation(unit)
}

/// The scheme length at `i` (`http://` or `https://`, any case).
fn scheme_len_at(units: &[u16], i: usize) -> Option<usize> {
    let lower = ascii_lower;
    let rest = units.get(i..)?;
    let starts = |word: &[u16]| {
        rest.len() >= word.len()
            && rest[..word.len()]
                .iter()
                .zip(word)
                .all(|(a, b)| lower(*a) == *b)
    };
    if starts(&[
        b'h' as u16,
        b't' as u16,
        b't' as u16,
        b'p' as u16,
        b's' as u16,
        b':' as u16,
        b'/' as u16,
        b'/' as u16,
    ]) {
        Some(8)
    } else if starts(&[
        b'h' as u16,
        b't' as u16,
        b't' as u16,
        b'p' as u16,
        b':' as u16,
        b'/' as u16,
        b'/' as u16,
    ]) {
        Some(7)
    } else {
        None
    }
}

/// The next `URL_START` match (scheme plus a first link character)
/// at or after `from`.
fn find_url_start(units: &[u16], from: usize) -> Option<usize> {
    let mut i = from;
    while i < units.len() {
        if let Some(len) = scheme_len_at(units, i) {
            let first = i + len;
            if first < units.len() && !is_link_first_excluded(units[first]) {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// TS `linkEnd`: the cut where an unmatched closer appears.
fn link_end(units: &[u16], start: usize, limit: usize) -> usize {
    let mut parentheses: i32 = 0;
    let mut brackets: i32 = 0;
    let mut i = start;
    while i < limit {
        match units[i] {
            0x28 => parentheses += 1,
            0x29 => {
                parentheses -= 1;
                if parentheses < 0 {
                    return i;
                }
            }
            0x5B => brackets += 1,
            0x5D => {
                brackets -= 1;
                if brackets < 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    limit
}

/// TS `linkUrl`: trailing punctuation, the closing-quote rule, and
/// the paired-bold unwrapping.
fn link_url(units: &[u16], start: usize, end: usize) -> Option<String> {
    let slice = &units[start..end];
    let mut trimmed_len = slice.len();
    while trimmed_len > 0
        && matches!(
            slice[trimmed_len - 1],
            0x2E | 0x2C | 0x3B | 0x3A | 0x21 | 0x3F
        )
    {
        trimmed_len -= 1;
    }
    let mut url: Vec<u16> = slice[..trimmed_len].to_vec();
    if start > 0 && units[start - 1] == 0x2018 && url.last() == Some(&0x2019) {
        url.pop();
    }
    let before_opener = if start >= 3 {
        Some(units[start - 3])
    } else {
        None
    };
    let ends_bold =
        url.len() >= 2 && url[url.len() - 2] == b'*' as u16 && url[url.len() - 1] == b'*' as u16;
    let has_bold_wrapper = ends_bold
        && start >= 2
        && units[start - 2] == b'*' as u16
        && units[start - 1] == b'*' as u16
        && before_opener != Some(b'*' as u16)
        && before_opener != Some(b'\\' as u16)
        && !(url.len() >= 3 && url[url.len() - 3] == b'\\' as u16)
        && !(before_opener == Some(b'`' as u16) && units.get(end) == Some(&(b'`' as u16)));
    if !has_bold_wrapper {
        return Some(from_units(&url));
    }
    let unwrapped = &url[..url.len() - 2];
    if scheme_len_at(unwrapped, 0).is_some_and(|len| len == unwrapped.len()) {
        return None;
    }
    Some(from_units(unwrapped))
}

fn find_links(units: &[u16]) -> Vec<String> {
    let mut links = Vec::new();
    let mut pos = 0;
    while let Some(match_start) = find_url_start(units, pos) {
        let scheme_len = scheme_len_at(units, match_start).unwrap_or(0);
        let mut match_end = match_start + scheme_len + 1;
        while match_end < units.len() && !is_link_rest_excluded(units[match_end]) {
            match_end += 1;
        }
        let limit = match_end;
        let mut start = match_start;
        while start < limit {
            let end = link_end(units, start, limit);
            if let Some(url) = link_url(units, start, end) {
                links.push(url);
            }
            start = find_url_start(units, end).unwrap_or(limit);
        }
        pos = limit;
    }
    links
}

/// TS `extractLinksFromText`: each link once, in order.
pub fn extract_links(text: &str) -> Vec<String> {
    let units = utf16_units(text);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for link in find_links(&units) {
        if seen.insert(link.clone()) {
            out.push(link);
        }
    }
    out
}

/// TS `isOpaqueName` (display-name.ts): deliberately narrow —
// complete tokens only, never substrings of prose or short handles.
fn is_opaque_name(name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    let class_word = |start: usize, end: usize| {
        chars[start..end]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
    };
    // ^__[A-Za-z0-9_-]+__$
    if name.len() > 4
        && name.starts_with("__")
        && name.ends_with("__")
        && class_word(2, chars.len() - 2)
    {
        return true;
    }
    // UUID, any case.
    if chars.len() == 36
        && [8usize, 13, 18, 23].iter().all(|&i| chars[i] == '-')
        && chars
            .iter()
            .enumerate()
            .all(|(i, c)| [8usize, 13, 18, 23].contains(&i) || c.is_ascii_hexdigit())
    {
        return true;
    }
    let has_digit = chars.iter().any(|c| c.is_ascii_digit());
    // Cuid v1 and cuid2 shapes.
    if has_digit
        && ((chars.len() == 25
            && chars[0] == 'c'
            && chars[1..]
                .iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
            || (chars.len() == 24
                && chars[0].is_ascii_lowercase()
                && chars[1..]
                    .iter()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())))
    {
        return true;
    }
    // Long unstructured tokens with interspersed digits and casing.
    if chars.len() >= 20
        && class_word(0, chars.len())
        && chars.iter().any(|c| c.is_ascii_lowercase())
        && chars.iter().any(|c| c.is_ascii_uppercase())
        && has_digit
        && !is_word_then_digits(&chars)
        && !matches_word_pattern(&chars)
    {
        return true;
    }
    false
}

/// ^[A-Za-z_-]+[0-9]+$
fn is_word_then_digits(chars: &[char]) -> bool {
    let first_digit = chars.iter().position(|c| c.is_ascii_digit());
    let Some(split) = first_digit else {
        return false;
    };
    split > 0
        && chars[..split]
            .iter()
            .all(|c| c.is_ascii_alphabetic() || *c == '_' || *c == '-')
        && chars[split..].iter().all(|c| c.is_ascii_digit())
}

/// ^[A-Za-z][a-z]*(?:[A-Z][a-z]+|[0-9]|[_-][A-Za-z][a-z]+)*$
fn matches_word_pattern(chars: &[char]) -> bool {
    if chars.is_empty() || !chars[0].is_ascii_alphabetic() {
        return false;
    }
    let mut i = 1;
    while i < chars.len() && chars[i].is_ascii_lowercase() {
        i += 1;
    }
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_uppercase() {
            i += 1;
            let start = i;
            while i < chars.len() && chars[i].is_ascii_lowercase() {
                i += 1;
            }
            if i == start {
                return false;
            }
        } else if c.is_ascii_digit() {
            i += 1;
        } else if c == '_' || c == '-' {
            i += 1;
            if i >= chars.len() || !chars[i].is_ascii_alphabetic() {
                return false;
            }
            i += 1;
            let start = i;
            while i < chars.len() && chars[i].is_ascii_lowercase() {
                i += 1;
            }
            if i == start {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

/// TS `displayName(name, fallback)`: the trimmed name when it reads
/// as a name (a letter or digit, not an opaque token), else the
/// fallback.
pub fn display_name(name: &str, fallback: &str) -> String {
    let trimmed = name.trim();
    if !trimmed.is_empty()
        && trimmed.chars().any(|c| c.is_alphanumeric())
        && !is_opaque_name(trimmed)
    {
        trimmed.to_string()
    } else {
        fallback.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_string()).collect()
    }

    #[test]
    fn extracts_http_and_https_links() {
        assert_eq!(
            extract_links("see https://example.com/docs and http://test.local/x."),
            owned(&["https://example.com/docs", "http://test.local/x"])
        );
    }

    #[test]
    fn drops_paired_bold_markers_and_deduplicates() {
        let url = "https://example.com/docs";
        assert_eq!(
            extract_links(&format!("See **{url}**. Also see {url}.")),
            owned(&[url])
        );
    }

    #[test]
    fn bold_link_trailing_punctuation() {
        let url = "https://example.com/report";
        for punctuation in [".", ",", ";", ":", "!", "?"] {
            assert_eq!(
                extract_links(&format!(
                    "See **{url}{punctuation}**. Also see {url}{punctuation}."
                )),
                owned(&[&format!("{url}{punctuation}"), url])
            );
        }
    }

    #[test]
    fn keeps_stars_and_balanced_parentheses_in_a_bold_link() {
        let url = "https://example.com/a_(b)/*.md?pattern=*";
        assert_eq!(extract_links(&format!("(**{url}**).")), owned(&[url]));
    }

    #[test]
    fn keeps_stars_in_links_without_a_matching_bold_opener() {
        assert_eq!(
            extract_links(
                r"https://example.com/docs** https://example.com/*.md \**https://example.com/raw**"
            ),
            owned(&[
                "https://example.com/docs**",
                "https://example.com/*.md",
                "https://example.com/raw**",
            ])
        );
    }

    #[test]
    fn keeps_literal_stars_when_escaped_or_code_wrapped() {
        assert_eq!(
            extract_links(r"**https://example.com/raw\**"),
            owned(&[r"https://example.com/raw\**"])
        );
        assert_eq!(
            extract_links("`**https://example.com/raw**`"),
            owned(&["https://example.com/raw**"])
        );
    }

    #[test]
    fn ignores_a_bare_scheme_inside_bold_markers() {
        assert_eq!(
            extract_links("**https://** https://example.com/docs"),
            owned(&["https://example.com/docs"])
        );
    }

    #[test]
    fn excludes_code_delimiters_and_deduplicates() {
        let url = "https://example.com/docs";
        for delimiter in ["`", "``", "```"] {
            assert_eq!(
                extract_links(&format!("{url} {delimiter}{url}{delimiter}")),
                owned(&[url])
            );
        }
    }

    #[test]
    fn separates_adjacent_code_links() {
        assert_eq!(
            extract_links("`https://example.com/a``http://example.com/%60b`"),
            owned(&["https://example.com/a", "http://example.com/%60b"])
        );
    }

    #[test]
    fn ignores_a_bare_scheme_before_a_code_delimiter() {
        assert_eq!(
            extract_links("`https://` https://example.com/a)https://`"),
            owned(&["https://example.com/a"])
        );
    }

    #[test]
    fn keeps_complete_ipv6_urls() {
        for url in [
            "https://[2001:db8::1]/guide",
            "http://[::1]:8080/guide?q=search#part",
            "https://[::ffff:192.0.2.1]:8443/guide",
            "https://[2001:db8::1]",
        ] {
            assert_eq!(extract_links(&format!("see {url}.")), owned(&[url]));
        }
    }

    #[test]
    fn keeps_ipv6_brackets_inside_a_wrapped_link() {
        for text in [
            "[https://[2001:db8::1]/guide]",
            "[docs](https://[2001:db8::1]/guide)",
            "([docs](https://[2001:db8::1]/guide)).",
        ] {
            assert_eq!(extract_links(text), owned(&["https://[2001:db8::1]/guide"]));
        }
    }

    #[test]
    fn stops_at_unmatched_closing_square_brackets() {
        assert_eq!(
            extract_links("[https://example.com/guide],[https://[2001:db8::1]/guide]"),
            owned(&["https://example.com/guide", "https://[2001:db8::1]/guide",])
        );
    }

    #[test]
    fn keeps_balanced_parentheses_and_square_brackets_in_one_url() {
        assert_eq!(
            extract_links("[docs](https://[2001:db8::1]/a_(b))"),
            owned(&["https://[2001:db8::1]/a_(b)"])
        );
    }

    #[test]
    fn ignores_a_bare_scheme_before_an_unmatched_closing_square_bracket() {
        assert_eq!(extract_links("https://]"), owned(&[]));
        assert_eq!(
            extract_links("[https://example.com/guide]https://]"),
            owned(&["https://example.com/guide"])
        );
    }

    #[test]
    fn keeps_balanced_parentheses_inside_a_link() {
        assert_eq!(
            extract_links(
                "read https://en.wikipedia.org/wiki/Rust_(programming_language), or (see https://example.com/docs)."
            ),
            owned(&[
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
                "https://example.com/docs",
            ])
        );
        assert_eq!(
            extract_links("(https://example.com/a_(b))."),
            owned(&["https://example.com/a_(b)"])
        );
        assert_eq!(
            extract_links("**[docs](https://example.com/docs)** and ((https://x.test/y)))"),
            owned(&["https://example.com/docs", "https://x.test/y"])
        );
    }

    #[test]
    fn keeps_adjacent_wrapped_links() {
        assert_eq!(
            extract_links("(https://example.com/a),(https://example.com/b)"),
            owned(&["https://example.com/a", "https://example.com/b"])
        );
    }

    #[test]
    fn ignores_a_bare_scheme_after_an_unmatched_closing_parenthesis() {
        assert_eq!(
            extract_links("https://example.com/docs)https://"),
            owned(&["https://example.com/docs"])
        );
    }

    #[test]
    fn handles_many_adjacent_wrapped_links() {
        assert_eq!(
            extract_links(&"(https://x.test/),".repeat(50_000)),
            owned(&["https://x.test/"])
        );
        assert_eq!(
            extract_links(&"[https://[2001:db8::1]/guide],".repeat(50_000)),
            owned(&["https://[2001:db8::1]/guide"])
        );
    }

    #[test]
    fn stops_a_link_at_cjk_punctuation_and_quotes() {
        for (text, url) in [
            ("详情见https://a.com/x。后面", "https://a.com/x"),
            ("请访问（https://a.com/x）。", "https://a.com/x"),
            ("「https://a.com/x」", "https://a.com/x"),
            ("『https://a.com/x』", "https://a.com/x"),
            ("【https://a.com/x】", "https://a.com/x"),
            ("《https://a.com/x》", "https://a.com/x"),
            (
                "见https://a.com/x，或https://b.com/y、https://c.com/z；",
                "https://a.com/x",
            ),
            ("‘https://a.com/x’", "https://a.com/x"),
            ("“https://a.com/x”", "https://a.com/x"),
            ("«https://a.com/x»", "https://a.com/x"),
        ] {
            assert_eq!(extract_links(text).first().map(String::as_str), Some(url));
        }
    }

    #[test]
    fn splits_full_width_separated_links() {
        assert_eq!(
            extract_links("见https://a.com/x，或https://b.com/y、https://c.com/z；"),
            owned(&["https://a.com/x", "https://b.com/y", "https://c.com/z"])
        );
    }

    #[test]
    fn keeps_cjk_letters_inside_a_link_path() {
        for url in [
            "https://zh.wikipedia.org/wiki/中文",
            "https://ja.wikipedia.org/wiki/東京",
            "https://ko.wikipedia.org/wiki/서울",
        ] {
            assert_eq!(extract_links(&format!("阅读{url}。")), owned(&[url]));
        }
    }

    #[test]
    fn keeps_an_apostrophe_inside_a_bare_link_path() {
        assert_eq!(
            extract_links("see https://example.com/O’Connor."),
            owned(&["https://example.com/O’Connor"])
        );
        assert_eq!(
            extract_links("see ‘https://example.com/O’Connor’."),
            owned(&["https://example.com/O’Connor"])
        );
    }

    #[test]
    fn matches_case_insensitive_substrings() {
        assert!(matches_search_query("Venue", "Research venues"));
        assert!(!matches_search_query("missing", "Research venues"));
    }

    #[test]
    fn escapes_like_wildcards() {
        assert_eq!(escape_search_wildcards("50% off"), "50\\% off");
        assert_eq!(escape_search_wildcards("under_score"), "under\\_score");
        assert_eq!(escape_search_wildcards("back\\slash"), "back\\\\slash");
        assert_eq!(escape_search_wildcards("venue"), "venue");
        assert_eq!(escape_search_wildcards(""), "");
    }

    #[test]
    fn escapes_json_for_jsonb_text_patterns() {
        // Expected values are the TS expectations: the JSON rendering
        // of the query with every backslash doubled by the LIKE escape.
        assert_eq!(
            escape_json_search_wildcards(r"back\\slash"),
            r"back\\\\\\\\slash"
        );
        assert_eq!(
            escape_json_search_wildcards("say \"hi\""),
            r#"say \"hi\""#.replace('\\', "\\\\")
        );
        assert_eq!(escape_json_search_wildcards("50%_off"), r"50\%\_off");
        assert_eq!(escape_json_search_wildcards("line\nbreak"), r"line\\nbreak");
        assert_eq!(escape_json_search_wildcards("venue"), "venue");
        assert_eq!(escape_json_search_wildcards("café/東京"), "café/東京");
        assert_eq!(
            escape_json_search_wildcards("\u{8}\u{c}\r\t\u{1}"),
            r"\\b\\f\\r\\t\\u0001"
        );
    }

    #[test]
    fn builds_a_short_snippet_around_the_query() {
        let text = "alpha beta gamma delta epsilon zeta eta theta";
        assert_eq!(snippet_with_max(text, "gamma", 20), "alpha beta gamma del…");
    }

    #[test]
    fn opens_at_a_word_instead_of_the_middle_of_one() {
        let text = "**Checklist** with *italic* and `code`.\n\nThe unique search phrase is marigold checklist.";
        assert_eq!(
            snippet_around_match(text, "marigold"),
            "…`code`.\n\nThe unique search phrase is marigold checklist."
        );
    }

    #[test]
    fn keeps_the_match_after_characters_that_expand_when_lowercased() {
        let dotted = "\u{130}";
        let text = format!("{} needle result details", dotted.repeat(50));
        assert!(matches_search_query("needle", &text));
        assert_eq!(
            snippet_around_match(&text, " NEEDLE "),
            format!("…{} needle result details", dotted.repeat(39))
        );
    }

    #[test]
    fn preserves_snippet_bounds_and_casing_after_lowercase_expansion() {
        let dotted = "\u{130}";
        let face = "\u{1F600}";
        let text = format!(
            "{} NeEdLe {}",
            format!("{dotted}{face}").repeat(50),
            "tail ".repeat(30)
        );
        let index = text.find("NeEdLe").unwrap();
        let units = utf16_units(&text);
        let unit_index = utf16_len(&text[..index]);
        let expected = format!("…{}…", from_units(&units[unit_index - 40..unit_index + 80]));
        assert_eq!(snippet_around_match(&text, "needle"), expected);
    }

    #[test]
    fn maps_a_match_within_an_expanded_character_back_to_that_character() {
        for query in ["i", "\u{307}", "i\u{307}"] {
            let text = format!("{}İ result details", "x".repeat(80));
            assert!(matches_search_query(query, &text), "{query:?}");
            assert_eq!(
                snippet_around_match(&text, query),
                format!("…{}İ result details", "x".repeat(40))
            );
        }
    }

    #[test]
    fn retains_whole_string_lowercase_matching_for_contextual_characters() {
        let dotted = "\u{130}";
        let text = format!("{} ΟΣ result details", dotted.repeat(50));
        assert!(matches_search_query("ος", &text));
        assert_eq!(
            snippet_around_match(&text, "ος"),
            format!("…{} ΟΣ result details", dotted.repeat(39))
        );
    }

    #[test]
    fn keeps_the_leading_fallback() {
        let dotted = "\u{130}";
        let text = dotted.repeat(150);
        for query in ["", "   ", "missing"] {
            assert_eq!(snippet_around_match(&text, query), dotted.repeat(120));
        }
    }

    #[test]
    fn keeps_a_character_whole_at_the_matching_snippet_start() {
        for character in ["\u{1F600}", "\u{20000}"] {
            let text = format!("xxxxx{character}{}needle", "a".repeat(39));
            let snippet = snippet_around_match(&text, "needle");
            assert_eq!(snippet, format!("…{character}{}needle", "a".repeat(39)));
            // No lone surrogates: from_utf16 on the snippet must round-trip.
            let units: Vec<u16> = snippet.encode_utf16().collect();
            assert!(String::from_utf16(&units).is_ok());
        }
    }

    #[test]
    fn keeps_a_character_whole_at_the_matching_snippet_end() {
        for character in ["\u{1F600}", "\u{20000}"] {
            let prefix = format!("needle{}", "a".repeat(113));
            let snippet = snippet_around_match(&format!("{prefix}{character}z"), "needle");
            assert_eq!(snippet, format!("{prefix}…"));
            let units: Vec<u16> = snippet.encode_utf16().collect();
            assert!(String::from_utf16(&units).is_ok());
        }
    }

    #[test]
    fn keeps_the_leading_fallback_well_formed() {
        let prefix = "a".repeat(119);
        for query in ["", "   ", "missing"] {
            assert_eq!(
                snippet_around_match(&format!("{prefix}\u{1F600}z"), query),
                prefix
            );
        }
    }

    #[test]
    fn keeps_both_boundaries_whole_within_budget() {
        let face = "\u{1F600}";
        let body = format!("{face}{}needle{}", "a".repeat(39), "b".repeat(72));
        let snippet = snippet_around_match(&format!("xxxxx{body}{face}z"), "needle");
        assert_eq!(snippet, format!("…{body}…"));
        let inner = snippet
            .strip_prefix('…')
            .and_then(|s| s.strip_suffix('…'))
            .expect("both ellipses");
        assert_eq!(inner, body);
        assert!(utf16_len(inner) <= 120);
    }

    #[test]
    fn respects_a_fallback_budget_without_splitting_a_character() {
        for (max_len, expected) in [(0usize, ""), (1, ""), (2, "\u{1F600}")] {
            let snippet = snippet_with_max("\u{1F600}tail", "", max_len);
            assert_eq!(snippet, expected);
            assert!(utf16_len(&snippet) <= max_len);
        }
    }

    #[test]
    fn omits_the_leading_ellipsis_when_the_start_reaches_the_boundary() {
        let face = "\u{1F600}";
        let text = format!("{face}{}needle", "a".repeat(39));
        assert_eq!(snippet_around_match(&text, "needle"), text);
    }

    #[test]
    fn retains_a_whole_character_that_fits_exactly_at_the_end() {
        let face = "\u{1F600}";
        let body = format!("needle{}{face}", "a".repeat(112));
        assert_eq!(
            snippet_around_match(&format!("{body}tail"), "needle"),
            format!("{body}…")
        );
    }

    #[test]
    fn display_name_fallbacks() {
        assert_eq!(display_name("Scout", ""), "Scout");
        assert_eq!(display_name("  Scout  ", ""), "Scout");
        assert_eq!(display_name("", "fallback"), "fallback");
        assert_eq!(display_name("!!!", "fallback"), "fallback");
        assert_eq!(
            display_name("c9f8e7d6c5b4a39281706f5a1", "fallback"),
            "fallback"
        );
        assert_eq!(
            display_name("12345678-1234-1234-1234-123456789abc", "fallback"),
            "fallback"
        );
        assert_eq!(display_name("R2D2", ""), "R2D2");
    }
}
