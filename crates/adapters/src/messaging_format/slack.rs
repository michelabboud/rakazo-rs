//! Slack's sent text (MSG-25 F13): the markdown itself,
//! emoji placeholders resolved for Slack and each bare
//! `@name` measured as wide as its `<@id>` form can be.

use super::{EmojiPlatform, convert_emoji_placeholders};

/// Slack user ids are at most this long; the adapter
/// rewrites `@name` to `<@name>` or `<@id>`.
const SLACK_USER_ID_LENGTH: usize = 12;

/// Both texts a part may be sent as (one for Slack).
pub fn slack_payloads(markdown: &str) -> Vec<String> {
    let converted = convert_emoji_placeholders(markdown, EmojiPlatform::Slack);
    vec![replace_bare_mentions(&converted, |name| {
        let mut padded = name.to_owned();
        while padded.len() < SLACK_USER_ID_LENGTH {
            padded.push('U');
        }
        format!("<@{padded}>")
    })]
}

fn is_letter(c: char) -> bool {
    c.is_ascii_alphabetic()
}

fn is_number(c: char) -> bool {
    c.is_ascii_digit()
}

fn is_word(c: Option<char>) -> bool {
    c.is_some_and(|c| is_letter(c) || is_number(c) || c == '_')
}

fn is_host(c: char) -> bool {
    is_letter(c) || is_number(c) || c == '.' || c == '-'
}

fn is_boundary(c: char) -> bool {
    c == '<' || c == '>' || c.is_whitespace()
}

fn starts_with_at(chars: &[char], index: usize, value: &str) -> bool {
    let value_chars: Vec<char> = value.chars().collect();
    if index + value_chars.len() > chars.len() {
        return false;
    }
    chars[index..index + value_chars.len()]
        .iter()
        .zip(value_chars.iter())
        .all(|(left, right)| left.eq_ignore_ascii_case(right))
}

fn find_url_end(chars: &[char], index: usize, end: usize) -> usize {
    let prefix = if starts_with_at(chars, index, "https://") {
        8
    } else if starts_with_at(chars, index, "http://") {
        7
    } else {
        return index;
    };
    if index + prefix >= end {
        return index;
    }
    let mut cursor = index + prefix;
    while cursor < end && !is_boundary(chars[cursor]) {
        cursor += 1;
    }
    cursor
}

fn find_host_end(chars: &[char], index: usize, end: usize) -> usize {
    if index >= end || !(is_letter(chars[index]) || is_number(chars[index])) {
        return index;
    }
    if index > 0 && is_host(chars[index - 1]) {
        return index;
    }
    let mut cursor = index;
    while cursor < end && is_host(chars[cursor]) {
        cursor += 1;
    }
    let separator = chars.get(cursor).copied();
    if !matches!(separator, Some('/' | '?' | '#')) {
        return index;
    }
    let host: String = chars[index..cursor].iter().collect();
    let dot = host.rfind('.');
    let suffix_ok = dot.is_some_and(|dot| {
        dot > 0 && host[dot + 1..].len() >= 2 && host[dot + 1..].chars().all(is_letter)
    });
    if !suffix_ok {
        return index;
    }
    cursor += 1;
    while cursor < end && !is_boundary(chars[cursor]) {
        cursor += 1;
    }
    cursor
}

fn find_code_end(chars: &[char], index: usize, end: usize) -> usize {
    if chars[index] != '`' {
        return index;
    }
    let fence = chars[index..]
        .iter()
        .take(3)
        .collect::<String>()
        .starts_with("```");
    let marker_len = if fence { 3 } else { 1 };
    let start = index + marker_len;
    let mut close = start;
    while close + marker_len <= end {
        let window: String = chars[close..close + marker_len].iter().collect();
        if window == if fence { "```" } else { "`" } {
            break;
        }
        close += 1;
    }
    if close + marker_len > end {
        return index;
    }
    if !fence && chars[start..close].contains(&'\n') {
        return index;
    }
    close + marker_len
}

fn replace_range(
    chars: &[char],
    start: usize,
    end: usize,
    replacer: &dyn Fn(&str) -> String,
    angles: bool,
) -> String {
    let mut result = String::new();
    let mut index = start;
    while index < end {
        let code_end = find_code_end(chars, index, end);
        if code_end > index {
            result.extend(&chars[index..code_end]);
            index = code_end;
            continue;
        }
        if angles && chars[index] == '<' {
            let mut cursor = index + 1;
            while cursor < end && !matches!(chars[cursor], '>' | '\n' | '\r') {
                cursor += 1;
            }
            if cursor < end && chars[cursor] == '>' {
                result.extend(&chars[index..=cursor]);
                index = cursor + 1;
                continue;
            }
            result.push_str(&replace_range(chars, index, cursor, replacer, false));
            index = cursor;
            continue;
        }
        let url_end = find_url_end(chars, index, end);
        if url_end > index {
            result.extend(&chars[index..url_end]);
            index = url_end;
            continue;
        }
        let host_end = find_host_end(chars, index, end);
        if host_end > index {
            result.extend(&chars[index..host_end]);
            index = host_end;
            continue;
        }
        if chars[index] == '@'
            && chars
                .get(index.wrapping_sub(1))
                .is_some_and(|c| *c != '<' || index == 0)
            && (index == 0 || chars[index - 1] != '<')
            && !is_word(index.checked_sub(1).and_then(|at| chars.get(at)).copied())
            && is_word(chars.get(index + 1).copied())
        {
            let mut cursor = index + 2;
            while cursor < end && is_word(chars.get(cursor).copied()) {
                cursor += 1;
            }
            let mention: String = chars[index..cursor].iter().collect();
            let name: String = chars[index + 1..cursor].iter().collect();
            result.push_str(&replacer(&name));
            let _ = mention;
            index = cursor;
            continue;
        }
        result.push(chars[index]);
        index += 1;
    }
    result
}

/// `@chat-adapter/shared` `replaceBareMentions`: bare
/// `@name` mentions outside code, angle brackets and URLs
/// are rewritten through `replacer(name)`.
pub fn replace_bare_mentions(text: &str, replacer: impl Fn(&str) -> String) -> String {
    let chars: Vec<char> = text.chars().collect();
    replace_range(&chars, 0, chars.len(), &replacer, true)
}
