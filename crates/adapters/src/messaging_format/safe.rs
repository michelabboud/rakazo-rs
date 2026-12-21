//! `mdast-util-to-markdown`'s `safe` escaping (plus the
//! WhatsApp text handler): the unsafe-pattern table from
//! `unsafe.js` and the GFM table/footnote/strikethrough
//! additions, matched without regexes.

pub(super) fn encode_character_reference(ch: char) -> String {
    format!("&#x{:X};", ch as u32)
}

/// micromark `classifyCharacter`: 1 whitespace, 2
/// punctuation, otherwise undefined (letters and digits).
fn classify_character(ch: char) -> Option<u8> {
    if ch.is_whitespace() {
        Some(1)
    } else if !ch.is_alphanumeric() {
        Some(2)
    } else {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CtxPat {
    Eol,
    Cr,
    Lf,
    Digits,
    CloseBracket,
    OpenParenSpace,
    HashAlpha,
    LBracket,
    EolOrEnd,
    WsEol,
    WsEolStar,
    WsEolEnd,
    WsEolDash,
    BangSlashQAlpha,
    ColonDashPipe,
    Dash,
    TabSpaceColonDash,
    WordDotClass,
    WwwBefore,
    PsBefore,
    SlashAfter,
}

pub(super) struct UnsafePattern {
    pub(super) character: char,
    pub(super) before: Option<CtxPat>,
    pub(super) after: Option<CtxPat>,
    pub(super) at_break: bool,
    pub(super) in_constructs: &'static [&'static str],
    pub(super) not_in: &'static [&'static str],
}

const FULL_PHRASING_SPANS: &[&str] = &[
    "autolink",
    "destinationLiteral",
    "destinationRaw",
    "reference",
    "titleQuote",
    "titleApostrophe",
];
const PHRASING: &[&str] = &["phrasing"];
const NONE_STACK: &[&str] = &[];
const CODE_LANG: &[&str] = &["codeFencedLangGraveAccent", "codeFencedLangTilde"];

pub(super) const UNSAFE_PATTERNS: &[UnsafePattern] = &[
    UnsafePattern {
        character: '\t',
        before: None,
        after: Some(CtxPat::Eol),
        at_break: false,
        in_constructs: PHRASING,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\t',
        before: Some(CtxPat::Eol),
        after: None,
        at_break: false,
        in_constructs: PHRASING,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\t',
        before: None,
        after: None,
        at_break: false,
        in_constructs: CODE_LANG,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\r',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &[
            "codeFencedLangGraveAccent",
            "codeFencedLangTilde",
            "codeFencedMetaGraveAccent",
            "codeFencedMetaTilde",
            "destinationLiteral",
            "headingAtx",
        ],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\n',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &[
            "codeFencedLangGraveAccent",
            "codeFencedLangTilde",
            "codeFencedMetaGraveAccent",
            "codeFencedMetaTilde",
            "destinationLiteral",
            "headingAtx",
        ],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\r',
        before: Some(CtxPat::Eol),
        after: None,
        at_break: false,
        in_constructs: PHRASING,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\r',
        before: None,
        after: Some(CtxPat::Cr),
        at_break: false,
        in_constructs: PHRASING,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\n',
        before: Some(CtxPat::Lf),
        after: None,
        at_break: false,
        in_constructs: PHRASING,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\n',
        before: None,
        after: Some(CtxPat::Eol),
        at_break: false,
        in_constructs: PHRASING,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: ' ',
        before: None,
        after: Some(CtxPat::Eol),
        at_break: false,
        in_constructs: PHRASING,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: ' ',
        before: Some(CtxPat::Eol),
        after: None,
        at_break: false,
        in_constructs: PHRASING,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: ' ',
        before: None,
        after: None,
        at_break: false,
        in_constructs: CODE_LANG,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '!',
        before: None,
        after: Some(CtxPat::LBracket),
        at_break: false,
        in_constructs: PHRASING,
        not_in: FULL_PHRASING_SPANS,
    },
    UnsafePattern {
        character: '"',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["titleQuote"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '#',
        before: None,
        after: None,
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '#',
        before: None,
        after: Some(CtxPat::EolOrEnd),
        at_break: false,
        in_constructs: &["headingAtx"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '&',
        before: None,
        after: Some(CtxPat::HashAlpha),
        at_break: false,
        in_constructs: &[
            "codeFencedLangGraveAccent",
            "codeFencedLangTilde",
            "codeFencedMetaGraveAccent",
            "codeFencedMetaTilde",
            "destinationLiteral",
            "destinationRaw",
            "phrasing",
            "titleApostrophe",
            "titleQuote",
        ],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\'',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["titleApostrophe"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '(',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["destinationRaw"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '(',
        before: Some(CtxPat::CloseBracket),
        after: None,
        at_break: false,
        in_constructs: PHRASING,
        not_in: FULL_PHRASING_SPANS,
    },
    UnsafePattern {
        character: ')',
        before: Some(CtxPat::Digits),
        after: None,
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: ')',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["destinationRaw"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '*',
        before: None,
        after: Some(CtxPat::WsEolStar),
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '*',
        before: None,
        after: None,
        at_break: false,
        in_constructs: PHRASING,
        not_in: FULL_PHRASING_SPANS,
    },
    UnsafePattern {
        character: '+',
        before: None,
        after: Some(CtxPat::WsEol),
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '-',
        before: None,
        after: Some(CtxPat::WsEolDash),
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '.',
        before: Some(CtxPat::Digits),
        after: Some(CtxPat::WsEolEnd),
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '<',
        before: None,
        after: Some(CtxPat::BangSlashQAlpha),
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '<',
        before: None,
        after: Some(CtxPat::BangSlashQAlpha),
        at_break: false,
        in_constructs: PHRASING,
        not_in: FULL_PHRASING_SPANS,
    },
    UnsafePattern {
        character: '<',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["destinationLiteral"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '<',
        before: Some(CtxPat::OpenParenSpace),
        after: None,
        at_break: false,
        in_constructs: &["destinationRaw"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '=',
        before: None,
        after: None,
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '>',
        before: None,
        after: None,
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '>',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["destinationLiteral"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '[',
        before: None,
        after: None,
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '[',
        before: None,
        after: None,
        at_break: false,
        in_constructs: PHRASING,
        not_in: FULL_PHRASING_SPANS,
    },
    UnsafePattern {
        character: '[',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["label", "reference"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\\',
        before: None,
        after: Some(CtxPat::Eol),
        at_break: false,
        in_constructs: PHRASING,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: ']',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["label", "reference"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '_',
        before: None,
        after: None,
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '_',
        before: None,
        after: None,
        at_break: false,
        in_constructs: PHRASING,
        not_in: FULL_PHRASING_SPANS,
    },
    UnsafePattern {
        character: '`',
        before: None,
        after: None,
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '`',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["codeFencedLangGraveAccent", "codeFencedMetaGraveAccent"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '`',
        before: None,
        after: None,
        at_break: false,
        in_constructs: PHRASING,
        not_in: FULL_PHRASING_SPANS,
    },
    UnsafePattern {
        character: '~',
        before: None,
        after: None,
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '<',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["autolink"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '>',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["autolink"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\u{7f}',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["autolink"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\r',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["tableCell"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '\n',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["tableCell"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '|',
        before: None,
        after: Some(CtxPat::TabSpaceColonDash),
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '|',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["tableCell"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: ':',
        before: None,
        after: Some(CtxPat::Dash),
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '-',
        before: None,
        after: Some(CtxPat::ColonDashPipe),
        at_break: true,
        in_constructs: NONE_STACK,
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '[',
        before: None,
        after: None,
        at_break: false,
        in_constructs: &["label", "phrasing", "reference"],
        not_in: NONE_STACK,
    },
    UnsafePattern {
        character: '~',
        before: None,
        after: None,
        at_break: false,
        in_constructs: PHRASING,
        not_in: FULL_PHRASING_SPANS,
    },
    UnsafePattern {
        character: '@',
        before: Some(CtxPat::WordDotClass),
        after: Some(CtxPat::WordDotClass),
        at_break: false,
        in_constructs: PHRASING,
        not_in: AUTOLINK_LITERAL_NOT_IN,
    },
    UnsafePattern {
        character: '.',
        before: Some(CtxPat::WwwBefore),
        after: None,
        at_break: false,
        in_constructs: PHRASING,
        not_in: AUTOLINK_LITERAL_NOT_IN,
    },
    UnsafePattern {
        character: ':',
        before: Some(CtxPat::PsBefore),
        after: Some(CtxPat::SlashAfter),
        at_break: false,
        in_constructs: PHRASING,
        not_in: AUTOLINK_LITERAL_NOT_IN,
    },
];

const AUTOLINK_LITERAL_NOT_IN: &[&str] = &["autolink", "link", "image", "label"];

pub(super) fn pattern_in_scope(stack: &[&str], pattern: &UnsafePattern) -> bool {
    let in_ok = pattern.in_constructs.is_empty()
        || pattern
            .in_constructs
            .iter()
            .any(|name| stack.contains(name));
    let out_ok = !pattern.not_in.iter().any(|name| stack.contains(name));
    in_ok && out_ok
}

pub(super) fn contains_exact_backtick_run(value: &str, run: usize) -> bool {
    let chars: Vec<char> = value.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '`' {
            let start = index;
            while index < chars.len() && chars[index] == '`' {
                index += 1;
            }
            if index - start == run {
                return true;
            }
        } else {
            index += 1;
        }
    }
    false
}

pub(super) fn escape_pipes_in_code(value: &str) -> String {
    let mut result = String::new();
    let mut start = 0;
    let bytes: Vec<usize> = value.match_indices('|').map(|(at, _)| at).collect();
    for index in bytes {
        let mut before = index;
        while before > start && value.as_bytes()[before - 1] == b'\\' {
            before -= 1;
        }
        result.push_str(&value[start..index]);
        if (index - before) % 2 == 0 {
            result.push('\\');
        }
        start = index;
    }
    result.push_str(&value[start..]);
    result
}

fn match_before(pat: CtxPat, chars: &[char], end: usize) -> Option<usize> {
    match pat {
        CtxPat::Eol => (end > 0 && matches!(chars[end - 1], '\r' | '\n')).then(|| end - 1),
        CtxPat::Cr => (end > 0 && chars[end - 1] == '\r').then(|| end - 1),
        CtxPat::Lf => (end > 0 && chars[end - 1] == '\n').then(|| end - 1),
        CtxPat::Digits => {
            let mut start = end;
            while start > 0 && chars[start - 1].is_ascii_digit() {
                start -= 1;
            }
            (start < end).then_some(start)
        }
        CtxPat::CloseBracket => (end > 0 && chars[end - 1] == ']').then(|| end - 1),
        CtxPat::OpenParenSpace => (end > 0 && matches!(chars[end - 1], '(' | ' ')).then(|| end - 1),
        CtxPat::WordDotClass => (end > 0 && is_word_dot(chars[end - 1])).then(|| end - 1),
        CtxPat::WwwBefore => (end >= 3
            && chars[end - 3..end].iter().all(|c| matches!(c, 'w' | 'W')))
        .then(|| end - 3),
        CtxPat::PsBefore => {
            (end > 0 && matches!(chars[end - 1], 'p' | 'P' | 's' | 'S')).then(|| end - 1)
        }
        CtxPat::SlashAfter => None,
        _ => None,
    }
}

fn match_after(pat: CtxPat, chars: &[char], start: usize) -> bool {
    let at = |f: &dyn Fn(char) -> bool| chars.get(start).is_some_and(|c| f(*c));
    match pat {
        CtxPat::Eol => at(&|c| matches!(c, '\r' | '\n')),
        CtxPat::Cr => at(&|c| c == '\r'),
        CtxPat::Lf => at(&|c| c == '\n'),
        CtxPat::LBracket => at(&|c| c == '['),
        CtxPat::Dash => at(&|c| c == '-'),
        CtxPat::HashAlpha => at(&|c| c.is_ascii_alphabetic() || c == '#'),
        CtxPat::EolOrEnd => start >= chars.len() || at(&|c| matches!(c, '\r' | '\n')),
        CtxPat::WsEol => at(&|c| matches!(c, ' ' | '\t' | '\r' | '\n')),
        CtxPat::WsEolStar => at(&|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '*')),
        CtxPat::WsEolEnd => start >= chars.len() || at(&|c| matches!(c, ' ' | '\t' | '\r' | '\n')),
        CtxPat::WsEolDash => at(&|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '-')),
        CtxPat::BangSlashQAlpha => at(&|c| matches!(c, '!' | '/' | '?') || c.is_ascii_alphabetic()),
        CtxPat::ColonDashPipe => at(&|c| matches!(c, ':' | '-' | '|')),
        CtxPat::TabSpaceColonDash => at(&|c| matches!(c, '\t' | ' ' | ':' | '-')),
        CtxPat::WordDotClass => at(&is_word_dot),
        CtxPat::SlashAfter => at(&|c| c == '/'),
        CtxPat::Digits | CtxPat::CloseBracket | CtxPat::OpenParenSpace => false,
        CtxPat::WwwBefore | CtxPat::PsBefore => false,
    }
}

fn is_word_dot(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-' | '.')
}

fn context_matches(pattern: &UnsafePattern, chars: &[char], index: usize) -> bool {
    let mut cursor = index;
    if let Some(before_pat) = pattern.before {
        match match_before(before_pat, chars, cursor) {
            Some(start) => cursor = start,
            None => return false,
        }
    }
    if pattern.at_break {
        let mut k = cursor;
        while k > 0 && matches!(chars[k - 1], ' ' | '\t') {
            k -= 1;
        }
        if k == 0 || !matches!(chars[k - 1], '\r' | '\n') {
            return false;
        }
    }
    if let Some(after_pat) = pattern.after {
        return match_after(after_pat, chars, index + 1);
    }
    true
}

fn escape_backslashes(value: &str, after: &str) -> String {
    let whole: Vec<char> = value.chars().chain(after.chars()).collect();
    let value_len = value.chars().count();
    let mut result = String::new();
    let mut start = 0;
    for position in 0..value_len {
        if whole[position] == '\\'
            && whole
                .get(position + 1)
                .is_some_and(|c| c.is_ascii_punctuation())
        {
            result.extend(&whole[start..position]);
            result.push('\\');
            start = position;
        }
    }
    result.extend(&whole[start..value_len]);
    result
}

/// mdast `safe`: escape or encode the characters the
/// unsafe patterns flag in `input`, with `before`/`after`
/// as the surrounding context.
pub(super) fn safe_encode(
    stack: &[&str],
    input: &str,
    before: &str,
    after: &str,
    encode: &[char],
) -> String {
    let percent_encode = stack.contains(&"autolink");
    let value: Vec<char> = before
        .chars()
        .chain(input.chars())
        .chain(after.chars())
        .collect();
    let offset = before.chars().count();
    let end = value.len() - after.chars().count();
    let mut infos: std::collections::BTreeMap<usize, (bool, bool)> =
        std::collections::BTreeMap::new();
    for pattern in UNSAFE_PATTERNS {
        if !pattern_in_scope(stack, pattern) {
            continue;
        }
        let before_flag = pattern.before.is_some() || pattern.at_break;
        let after_flag = pattern.after.is_some();
        for index in 0..value.len() {
            if value[index] != pattern.character || !context_matches(pattern, &value, index) {
                continue;
            }
            match infos.get_mut(&index) {
                Some((before_seen, after_seen)) => {
                    if *before_seen && !before_flag {
                        *before_seen = false;
                    }
                    if *after_seen && !after_flag {
                        *after_seen = false;
                    }
                }
                None => {
                    infos.insert(index, (before_flag, after_flag));
                }
            }
        }
    }
    let positions: Vec<usize> = infos.keys().copied().collect();
    let mut result = String::new();
    let mut start = offset;
    let mut index = 0;
    while index < positions.len() {
        let position = positions[index];
        if position < start || position >= end {
            index += 1;
            continue;
        }
        // Intraword underscores (`a_b`) need no escape.
        if value[position] == '_'
            && position > 0
            && classify_character(value[position - 1]).is_none()
            && !infos.contains_key(&(position - 1))
            && !(position - 1 == offset && offset > 0 && matches!(value[offset - 1], '*' | '_'))
        {
            let mut sequence_end = position + 1;
            while sequence_end < end && value[sequence_end] == '_' {
                sequence_end += 1;
            }
            let skip = sequence_end - position - 1;
            if positions.get(index + skip) == Some(&(sequence_end - 1))
                && sequence_end < value.len()
                && classify_character(value[sequence_end]).is_none()
                && !infos.contains_key(&sequence_end)
                && !(sequence_end == end - 1
                    && value.get(end).is_some_and(|c| matches!(c, '*' | '_')))
            {
                index += skip;
                index += 1;
                continue;
            }
        }
        // A character whose escape is conditioned on a
        // neighbour that is itself plainly escaped is skipped.
        let next_plain = position + 1 < end
            && positions.get(index + 1) == Some(&(position + 1))
            && infos[&position].1
            && !infos[&(position + 1)].0
            && !infos[&(position + 1)].1;
        let prev_plain = position > offset
            && index > 0
            && positions[index - 1] == position - 1
            && infos[&position].0
            && !infos[&(position - 1)].0
            && !infos[&(position - 1)].1;
        if next_plain || prev_plain {
            index += 1;
            continue;
        }
        if start != position {
            let slice: String = value[start..position].iter().collect();
            if percent_encode {
                result.push_str(&slice);
            } else {
                result.push_str(&escape_backslashes(&slice, "\\"));
            }
        }
        start = position + 1;
        let ch = value[position];
        if percent_encode {
            result.push_str(&format!("%{:02X}", ch as u32));
        } else if ch.is_ascii_punctuation() && !encode.contains(&ch) {
            result.push('\\');
            result.push(ch);
        } else {
            result.push_str(&encode_character_reference(ch));
        }
        index += 1;
    }
    let rest: String = value[start..end].iter().collect();
    if percent_encode {
        result.push_str(&rest);
    } else {
        result.push_str(&escape_backslashes(&rest, after));
    }
    result
}

/// The inline-code line-break swap: a break an
/// `atBreak` pattern could read as a block start becomes a
/// space inside the code span.
pub(super) fn replace_at_break_newlines(value: &str) -> String {
    let mut chars: Vec<char> = value.chars().collect();
    for pattern in UNSAFE_PATTERNS.iter().filter(|p| p.at_break) {
        let mut index = 0;
        while index < chars.len() {
            if chars[index] == pattern.character && context_matches(pattern, &chars, index) {
                // The break the match starts at: walk back
                // over indent and any before-context.
                let mut cursor = index;
                if let Some(before_pat) = pattern.before
                    && let Some(start) = match_before(before_pat, &chars, cursor)
                {
                    cursor = start;
                }
                while cursor > 0 && matches!(chars[cursor - 1], ' ' | '\t') {
                    cursor -= 1;
                }
                if cursor > 0 && matches!(chars[cursor - 1], '\r' | '\n') {
                    let brk = cursor - 1;
                    if chars[brk] == '\n' && brk > 0 && chars[brk - 1] == '\r' {
                        chars[brk - 1] = ' ';
                        chars.remove(brk);
                        index = brk;
                        continue;
                    }
                    chars[brk] = ' ';
                }
            }
            index += 1;
        }
    }
    chars.into_iter().collect()
}

const WA_MARKERS: [char; 4] = ['*', '_', '~', '`'];

fn wa_boundary(ch: char) -> char {
    if WA_MARKERS.contains(&ch) { ' ' } else { ch }
}

/// Does `marker` pair up inside `subject` the way the
/// WhatsApp checker's regex requires (a flanking pair)?
fn wa_pair_matches(subject: &[char], marker: char) -> bool {
    let is_word = |c: char| c.is_alphanumeric();
    for open in 0..subject.len() {
        if subject[open] != marker {
            continue;
        }
        let before_ok = open == 0 || !is_word(subject[open - 1]);
        let next_ok = subject.get(open + 1).is_some_and(|c| !c.is_whitespace());
        if !before_ok || !next_ok {
            continue;
        }
        for close in open + 2..subject.len() {
            if subject[close] == marker
                && !subject[close - 1].is_whitespace()
                && subject.get(close + 1).is_none_or(|c| !is_word(*c))
            {
                return true;
            }
        }
    }
    false
}

/// The WhatsApp SDK's text handler: escape a marker only
/// where it could pair up or touch a neighbour marker,
/// and block-start signs after a line break.
pub(super) fn whatsapp_text(value: &str, before: &str, after: &str) -> String {
    let before_last = before.chars().last();
    let after_first = after.chars().next();
    let mut subject: Vec<char> = Vec::new();
    if let Some(c) = before_last {
        subject.push(wa_boundary(c));
    }
    subject.extend(value.chars());
    if let Some(c) = after_first {
        subject.push(wa_boundary(c));
    }
    let mut out = value.to_owned();
    for marker in WA_MARKERS {
        let touches = (value.starts_with(marker)
            && before_last.is_some_and(|c| WA_MARKERS.contains(&c)))
            || (value.ends_with(marker) && after_first.is_some_and(|c| WA_MARKERS.contains(&c)));
        if touches || (value.contains(marker) && wa_pair_matches(&subject, marker)) {
            out = out.replace(marker, &format!("\\{marker}"));
        }
    }
    wa_escape_block_starts(&out, before)
}

fn wa_escape_block_starts(value: &str, before: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut escaped: Vec<usize> = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let at_start = index == 0 || chars[index - 1] == '\n';
        if at_start {
            let escape_ok = index > 0 || before == "\n";
            if escape_ok
                && matches!(chars[index], '>' | '*' | '-')
                && chars.get(index + 1) == Some(&' ')
            {
                escaped.push(index);
                index += 2;
                continue;
            }
            let digits_start = index;
            while index < chars.len() && chars[index].is_ascii_digit() {
                index += 1;
            }
            if escape_ok
                && index > digits_start
                && chars.get(index) == Some(&'.')
                && chars.get(index + 1) == Some(&' ')
            {
                escaped.push(index);
                index += 2;
                continue;
            }
            index = digits_start + 1;
            continue;
        }
        index += 1;
    }
    let mut result = String::new();
    for (position, ch) in chars.iter().enumerate() {
        if escaped.contains(&position) {
            result.push('\\');
        }
        result.push(*ch);
    }
    result
}
