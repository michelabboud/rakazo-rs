//! Port of `~/projects/rakazo/packages/logging/src/redaction.ts`.
//!
//! The TS implementation is built on lookbehind-heavy regexes, which Rust's
//! `regex` crate cannot express, so each rule is rewritten as a hand scanner
//! with the same intent and order:
//! invalid-header echo, keyed secrets, Bearer, URL credentials, page share
//! links, emails, bare `sk-`/`ak_` keys and JWTs, then profile paths.
//! Rules repeat until a full round changes nothing (max 8 rounds, as in TS).
//!
//! Marker trick mirrors TS: already-written `[Redacted]` / `[user]` become
//! the private-use marks U+FDD0 / U+FDD1 up front (stray marks in the input
//! become U+FFFD), so a redaction never feeds a later rule a second time.
//!
//! Recorded deviations from the TS original:
//! - A value stopped by the TS "stop before next key" lookbehind is instead
//!   consumed token-wise; chained glued keys are redacted one by one.
//! - Escaped quoted values longer than 1024 chars are still read to their
//!   closing quote instead of being treated as unclosed. Both redact fully.
//! - `KEYED_SECRET_PATTERN_LENGTH` is not ported (JS engine detail).

/// Replacement written where a secret value was removed.
pub const REDACTED: &str = "[Redacted]";
/// Replacement written where a user profile path name was removed.
pub const USER: &str = "[user]";
/// Replacement for a cyclic value in TS; JSON values cannot cycle, kept for parity.
pub const CIRCULAR: &str = "[Circular]";

const REDACTED_MARK: char = '\u{FDD0}';
const USER_MARK: char = '\u{FDD1}';
const MAX_ROUNDS: usize = 8;

const REDACT_KEYS: &[&str] = &[
    "email",
    "prompt",
    "message",
    "messages",
    "body",
    "content",
    "text",
    "blocks",
    "parts",
    "input",
    "output",
    "stdout",
    "stderr",
    "arguments",
    "transcript",
    "completion",
    "html",
    "markdown",
    "query",
    "rawheaders",
    "headers",
];

const TOKEN_BUDGET_KEYS: &[&str] = &[
    "configuredmaxtokens",
    "requestedmaxtokens",
    "effectivemaxtokens",
    "fixedtokens",
    "protectedtokens",
    "protectedtoolsteptokens",
];

/// Secret names from TS `SECRET_NAMES` (lowercase substrings).
const SECRET_SUBSTRINGS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "authorization",
    "cookie",
    "credential",
];

fn contains_secret_name(word_lower: &str) -> bool {
    SECRET_SUBSTRINGS.iter().any(|s| word_lower.contains(s))
        || word_lower.contains("api-key")
        || word_lower.contains("api_key")
        || word_lower.contains("apikey")
}

fn contains_secret_or_email(word_lower: &str) -> bool {
    contains_secret_name(word_lower) || word_lower.contains("email")
}

/// Normalized structured-key check from TS `shouldRedactKey` (secret half):
/// `key.toLowerCase()` with every char outside `[a-z0-9_]` removed, then the
/// exact redaction set or a secret-name match.
pub fn key_is_sensitive(key: &str) -> bool {
    let normalized: String = key
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
        .collect();
    if REDACT_KEYS.contains(&normalized.as_str()) {
        return true;
    }
    contains_secret_name(&normalized)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_key_char(c: char) -> bool {
    is_word_char(c) || c == '-'
}

fn to_chars(s: &str) -> Vec<char> {
    s.chars().collect()
}

/// TS preprocessing: written markers become marks, stray marks become U+FFFD.
fn normalize_markers(chars: &[char]) -> Vec<char> {
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == REDACTED_MARK || chars[i] == USER_MARK {
            out.push('\u{FFFD}');
            i += 1;
        } else if starts_with_at(chars, i, REDACTED) {
            out.push(REDACTED_MARK);
            i += REDACTED.chars().count();
        } else if starts_with_at(chars, i, USER) {
            out.push(USER_MARK);
            i += USER.chars().count();
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn starts_with_at(chars: &[char], pos: usize, pat: &str) -> bool {
    pat.chars()
        .enumerate()
        .all(|(k, pc)| chars.get(pos + k) == Some(&pc))
}

fn find_subslice(chars: &[char], from: usize, pat: &[char]) -> Option<usize> {
    if pat.is_empty() || chars.len() < pat.len() {
        return None;
    }
    (from..=chars.len() - pat.len()).find(|&i| chars[i..i + pat.len()] == *pat)
}

fn line_end(chars: &[char], from: usize) -> usize {
    let mut i = from;
    while i < chars.len() && chars[i] != '\n' {
        i += 1;
    }
    i
}

/// Skip `[ \t]` (TS `[ \t]+` positions); returns the new index.
fn skip_spaces_tabs(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    i
}

/// TS `INVALID_HEADER_VALUE`: an echoed `Headers.append: "<value>" is an
/// invalid header value.` (value may span lines) collapses to one redaction.
/// An already-redacted value is left alone.
fn rule_invalid_header_value(chars: &[char]) -> Vec<char> {
    const PREFIX: &[char] = &[
        'H', 'e', 'a', 'd', 'e', 'r', 's', '.', 'a', 'p', 'p', 'e', 'n', 'd', ':', ' ',
    ];
    const SUFFIX: &str = " is an invalid header value.";
    let suffix: Vec<char> = SUFFIX.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if starts_with_at(chars, i, "Headers.append: ") {
            let qpos = i + PREFIX.len();
            let escaped = chars.get(qpos) == Some(&'\\') && chars.get(qpos + 1) == Some(&'"');
            let quote_at = if escaped { qpos + 1 } else { qpos };
            if chars.get(quote_at) == Some(&'"') {
                let open_len = quote_at + 1 - qpos; // 1 or 2 (backslash + quote)
                let after_open = quote_at + 1;
                // Already redacted: `"<MARK>" is an invalid header value.`
                let already = chars.get(after_open) == Some(&REDACTED_MARK)
                    && chars.get(after_open + 1) == Some(&'"')
                    && starts_with_at(chars, after_open + 2, SUFFIX);
                if already {
                    out.extend_from_slice(&chars[i..after_open + 1]);
                    i = after_open + 1;
                    continue;
                }
                // Find `<quote> is an invalid header value.` terminator.
                let mut end = chars.len();
                let mut j = after_open;
                while j < chars.len() {
                    if chars[j] == '"' && starts_with_at(chars, j + 1, SUFFIX) {
                        end = j + 1 + suffix.len();
                        break;
                    }
                    j += 1;
                }
                out.extend_from_slice(PREFIX);
                out.extend_from_slice(&chars[qpos..qpos + open_len]);
                out.push(REDACTED_MARK);
                out.extend_from_slice(&chars[qpos..qpos + open_len]);
                out.extend_from_slice(&suffix);
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// TS `BEARER`: `\bBearer\s+[^\s"',;&]+` (case-insensitive) becomes
/// `Bearer [Redacted]` with the scheme normalized to `Bearer`.
fn rule_bearer(chars: &[char]) -> Vec<char> {
    let lower: Vec<char> = chars.iter().map(|c| c.to_ascii_lowercase()).collect();
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let word_boundary = i == 0 || !is_word_char(chars[i - 1]);
        if word_boundary && starts_with_at(&lower, i, "bearer") {
            let mut j = i + 6;
            let ws_start = j;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j > ws_start {
                let val_start = j;
                while j < chars.len()
                    && !chars[j].is_whitespace()
                    && !matches!(chars[j], '"' | '\'' | ',' | ';' | '&')
                {
                    j += 1;
                }
                if j > val_start {
                    out.extend("Bearer ".chars());
                    out.push(REDACTED_MARK);
                    i = j;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

struct QuotedSpan {
    /// Index just past the closing quote sequence (or past the line end).
    end: usize,
    /// Opening sequence (backslashes + quote) as written.
    open: Vec<char>,
    /// Closing sequence as written; `None` when the value never closed.
    close: Option<Vec<char>>,
}

/// At `pos` a quote sequence may start: backslashes then `"` or `'`
/// (TS `QUOTE`, any escaping depth; the 16-cap is not enforced).
fn quote_seq_at(chars: &[char], pos: usize) -> Option<(usize, char, Vec<char>)> {
    let mut i = pos;
    while i < chars.len() && chars[i] == '\\' {
        i += 1;
    }
    match chars.get(i) {
        Some(q @ ('"' | '\'')) => Some((i + 1, *q, chars[pos..=i].to_vec())),
        _ => None,
    }
}

/// Consume a quoted value at `pos` (TS `quoted(...)`): the closing sequence
/// must repeat the opening backslash run and quote exactly. Without a close
/// the value runs to the end of its line (TS `UNCLOSED`).
fn consume_quoted(chars: &[char], pos: usize) -> Option<QuotedSpan> {
    let (after_open, _q, open) = quote_seq_at(chars, pos)?;
    if let Some(close_at) = find_subslice(chars, after_open, &open) {
        let close = chars[close_at..close_at + open.len()].to_vec();
        return Some(QuotedSpan {
            end: close_at + open.len(),
            open,
            close: Some(close),
        });
    }
    Some(QuotedSpan {
        end: line_end(chars, pos),
        open,
        close: None,
    })
}

/// Consume a one-level `[...]` / `{...}` at `pos` (TS `BRACKETED`): strings
/// inside are skipped whole; a nested bracket or a mismatched closer fails,
/// and the caller falls back to the unclosed rest-of-line rule.
fn consume_bracketed(chars: &[char], pos: usize) -> Option<usize> {
    let opener = *chars.get(pos)?;
    let closer = match opener {
        '[' => ']',
        '{' => '}',
        _ => return None,
    };
    let mut i = pos + 1;
    while i < chars.len() {
        match chars[i] {
            '\n' => return None,
            c if c == closer => return Some(i + 1),
            '[' | '{' | ']' | '}' => return None,
            '"' | '\'' => {
                let quote = chars[i];
                i += 1;
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == '\n' {
                        return None;
                    }
                    if chars[i] == '\\' {
                        i += 2;
                        continue;
                    }
                    if chars[i] == quote {
                        closed = true;
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return None;
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// Windows profile path at `pos` (TS `WINDOWS_PROFILE`): returns the index
/// just past the account name. The name stops before a drive prefix.
fn windows_profile_end(chars: &[char], pos: usize) -> Option<usize> {
    let drive = |p: usize| -> bool {
        chars.get(p).is_some_and(|c| c.is_ascii_alphabetic())
            && chars
                .get(p + 1)
                .is_some_and(|c| *c == ':' || *c == '\\' || *c == '/')
            && chars.get(p + 1) == Some(&':')
            && matches!(chars.get(p + 2), Some('\\') | Some('/'))
    };
    if !drive(pos) {
        return None;
    }
    let lower: Vec<char> = chars.iter().map(|c| c.to_ascii_lowercase()).collect();
    let mut i = pos + 2;
    if chars.get(i) != Some(&'\\') && chars.get(i) != Some(&'/') {
        return None;
    }
    i += 1;
    if !starts_with_at(&lower, i, "users") {
        return None;
    }
    i += 5;
    if chars.get(i) != Some(&'\\') && chars.get(i) != Some(&'/') {
        return None;
    }
    i += 1;
    let name_start = i;
    while i < chars.len() && !matches!(chars[i], '\\' | '/' | '\r' | '\n') && !drive(i) {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    Some(i)
}

/// POSIX profile path at `pos` (TS `POSIX_PROFILE`): `/home/<name>` or
/// `/Users/<name>`, where the name may hold up to three more space-separated
/// words when the path continues right after them. A name made only of
/// redaction marks does not match (it is already gone).
fn posix_profile_end(chars: &[char], pos: usize) -> Option<usize> {
    let mut i = if starts_with_at(chars, pos, "/Users/") {
        pos + 7
    } else if starts_with_at(chars, pos, "/home/") {
        pos + 6
    } else {
        return None;
    };
    let seg_start = i;
    while i < chars.len() && chars[i] != '/' && !chars[i].is_whitespace() {
        i += 1;
    }
    if i == seg_start
        || chars[seg_start..i]
            .iter()
            .all(|c| *c == REDACTED_MARK || *c == USER_MARK)
    {
        return None;
    }
    let mut end = i;
    for _ in 0..3 {
        if chars.get(end) != Some(&' ') {
            break;
        }
        let mut j = end + 1;
        let word_start = j;
        while j < chars.len()
            && (is_word_char(chars[j])
                || chars[j] == '.'
                || chars[j] == '-'
                || chars[j] == REDACTED_MARK
                || chars[j] == USER_MARK)
        {
            j += 1;
        }
        if j > word_start && chars.get(j) == Some(&'/') {
            end = j;
        } else {
            break;
        }
    }
    Some(end)
}

fn profile_end(chars: &[char], pos: usize) -> Option<usize> {
    windows_profile_end(chars, pos).or_else(|| posix_profile_end(chars, pos))
}

/// A run of non-whitespace at `pos` (TS `REST` core), returned end-exclusive.
fn token_run_end(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && !chars[i].is_whitespace() {
        i += 1;
    }
    i
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SepKind {
    Colon,
    Equals,
}

/// TS `SEPARATOR`: `\s*(?::|=>?)\s*` starting at `pos`.
fn parse_separator(chars: &[char], mut i: usize) -> Option<(usize, SepKind)> {
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let kind = match chars.get(i) {
        Some(':') => SepKind::Colon,
        Some('=') => SepKind::Equals,
        _ => return None,
    };
    i += 1;
    if kind == SepKind::Equals && chars.get(i) == Some(&'>') {
        i += 1;
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    Some((i, kind))
}

fn has_value_at(chars: &[char], pos: usize) -> bool {
    pos < chars.len() && !chars[pos].is_whitespace()
}

/// One header parameter tail (TS `PARAMETERS`): after a `,`/`;` (already
/// consumed or at `pos`), `[ \t]+ name (=|=>) value`. Returns the new end.
fn consume_parameters(chars: &[char], mut end: usize, value_start: usize) -> usize {
    loop {
        let mut j = end;
        if matches!(chars.get(j), Some(',') | Some(';')) {
            j += 1;
        } else if !(end > value_start && matches!(chars.get(end - 1), Some(',') | Some(';'))) {
            break;
        }
        let after_gap = skip_spaces_tabs(chars, j);
        if after_gap == j {
            break;
        }
        let mut k = after_gap;
        while k < chars.len() && (is_key_char(chars[k]) || chars[k] == '.') {
            k += 1;
        }
        if k == after_gap {
            break;
        }
        // Separator `=` or `=>` is required (TS `=>?`).
        if chars.get(k) != Some(&'=') {
            break;
        }
        k += 1;
        if chars.get(k) == Some(&'>') {
            k += 1;
        }
        // Parameter value: optional plain quoted part, then a token run,
        // with a scheme word (`Basic …` etc.) taking its credential too
        // (TS `PARAMETER_VALUE` scheme groups).
        if chars.get(k) == Some(&'"') {
            k += 1;
            while k < chars.len() && chars[k] != '"' && chars[k] != '\n' {
                k += 1;
            }
            if chars.get(k) == Some(&'"') {
                k += 1;
            }
        }
        let value_end = token_run_end(chars, k);
        let first: String = chars[k..value_end]
            .iter()
            .collect::<String>()
            .to_lowercase();
        end = value_end;
        if matches!(first.as_str(), "basic" | "bearer" | "digest" | "token") {
            let after_gap = skip_spaces_tabs(chars, end);
            if after_gap > end && has_value_at(chars, after_gap) {
                end = token_run_end(chars, after_gap);
            }
        }
    }
    end
}

/// Bare/free-context value at `pos` (TS `value(name)` free branch plus
/// `CREDENTIAL`/`PARAMETERS`): quoted, bracketed, profile path, or a token
/// run with an optional scheme word and credential, then parameters.
fn consume_free_value(chars: &[char], pos: usize, key_lower: &str) -> usize {
    if let Some(quoted) = consume_quoted(chars, pos) {
        // `quoted` followed by glued non-space chars (TS `REST`).
        return token_run_end(chars, quoted.end);
    }
    if matches!(chars.get(pos), Some('[') | Some('{')) {
        return match consume_bracketed(chars, pos) {
            Some(end) => token_run_end(chars, end),
            None => line_end(chars, pos),
        };
    }
    if let Some(end) = profile_end(chars, pos) {
        return token_run_end(chars, end);
    }
    // Generic credential: [scheme] token, parameters.
    let first_end = token_run_end(chars, pos);
    let first: String = chars[pos..first_end]
        .iter()
        .collect::<String>()
        .to_lowercase();
    let is_authorization = key_lower.contains("authorization");
    let scheme_like = !first.is_empty()
        && first
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && first
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let has_scheme = (is_authorization && scheme_like)
        || matches!(first.as_str(), "basic" | "bearer" | "digest" | "token");
    let mut end = first_end;
    if has_scheme {
        let after_gap = skip_spaces_tabs(chars, end);
        if after_gap > end && has_value_at(chars, after_gap) {
            end = token_run_end(chars, after_gap);
        }
    }
    consume_parameters(chars, end, pos)
}

/// Quoted-field value at `pos` (TS `value(name)` field branch): quoted,
/// bracketed, or a bare run of `[^\s,}\]]`; quote/bracket that never closes
/// takes the rest of the line. Returns (end, open_quote, close_quote).
fn consume_field_value(
    chars: &[char],
    pos: usize,
) -> (usize, Option<Vec<char>>, Option<Vec<char>>) {
    if let Some(quoted) = consume_quoted(chars, pos) {
        return (quoted.end, Some(quoted.open), quoted.close);
    }
    if matches!(chars.get(pos), Some('[') | Some('{')) {
        return match consume_bracketed(chars, pos) {
            Some(end) => (end, None, None),
            None => (line_end(chars, pos), None, None),
        };
    }
    let mut end = pos;
    while end < chars.len() && !chars[end].is_whitespace() && !matches!(chars[end], ',' | '}' | ']')
    {
        end += 1;
    }
    (end, None, None)
}

/// Try a quoted key at `pos` (TS `QUOTED_KEY` branch): optional backslashes,
/// quote, key run of `[\w.-]`, closing quote sequence, separator. The key
/// must contain a secret name or `email`.
/// Returns (consumed_end, replacement) when it matches with a value.
fn try_quoted_key(chars: &[char], pos: usize) -> Option<(usize, Vec<char>)> {
    let (after_open, quote, _open) = quote_seq_at(chars, pos)?;
    let mut i = after_open;
    let key_start = i;
    while i < chars.len() && (is_word_char(chars[i]) || chars[i] == '.' || chars[i] == '-') {
        i += 1;
    }
    if i == key_start {
        return None;
    }
    let key: String = chars[key_start..i].iter().collect();
    if !contains_secret_or_email(&key.to_lowercase()) {
        return None;
    }
    // Closing quote sequence: TS `QUOTE` = backslashes + same quote char.
    let mut j = i;
    while j < chars.len() && chars[j] == '\\' {
        j += 1;
    }
    if chars.get(j) != Some(&quote) {
        return None;
    }
    let after_close = j + 1;
    let (value_pos, _kind) = parse_separator(chars, after_close)?;
    if !has_value_at(chars, value_pos) {
        return None;
    }
    let (end, open_q, close_q) = consume_field_value(chars, value_pos);
    let mut replacement: Vec<char> = Vec::new();
    replacement.extend_from_slice(&chars[pos..value_pos]);
    if let (Some(open), Some(close)) = (&open_q, &close_q) {
        replacement.extend_from_slice(open);
        replacement.push(REDACTED_MARK);
        replacement.extend_from_slice(close);
    } else {
        replacement.push(REDACTED_MARK);
    }
    Some((end, replacement))
}

/// Try a bare key or flag at `pos` (TS `BARE_KEY` / `FLAG` branches).
/// Returns (consumed_end, replacement) when it matches with a value.
fn try_bare_key(chars: &[char], pos: usize) -> Option<(usize, Vec<char>)> {
    // Flag form: `--name<space/tab>value`.
    if chars.get(pos) == Some(&'-') && chars.get(pos + 1) == Some(&'-') {
        let mut i = pos + 2;
        let word_start = i;
        while i < chars.len() && is_key_char(chars[i]) {
            i += 1;
        }
        if i == word_start {
            return None;
        }
        let key: String = chars[word_start..i].iter().collect();
        if !contains_secret_name(&key.to_lowercase()) {
            return None;
        }
        let after_gap = skip_spaces_tabs(chars, i);
        if after_gap == i || chars.get(after_gap) == Some(&'-') || !has_value_at(chars, after_gap) {
            return None;
        }
        let end = consume_free_value(chars, after_gap, &key.to_lowercase());
        let mut replacement: Vec<char> = chars[pos..after_gap].to_vec();
        replacement.push(REDACTED_MARK);
        return Some((end, replacement));
    }
    if !is_key_char(chars[pos]) {
        return None;
    }
    let mut i = pos;
    while i < chars.len() && is_key_char(chars[i]) {
        i += 1;
    }
    // Dotted extension, only before `=` (TS: `(?:\.[\w-]+){1,4}(?=\s*=)`).
    let mut extended = i;
    let mut dots = 0;
    while dots < 4 && chars.get(extended) == Some(&'.') {
        let mut j = extended + 1;
        let seg_start = j;
        while j < chars.len() && is_key_char(chars[j]) {
            j += 1;
        }
        if j == seg_start {
            break;
        }
        let mut k = j;
        while k < chars.len() && chars[k].is_whitespace() {
            k += 1;
        }
        if chars.get(k) == Some(&'=') {
            extended = j;
            dots += 1;
        } else {
            break;
        }
    }
    let key_end = if dots > 0 { extended } else { i };
    let key: String = chars[pos..key_end].iter().collect();
    let key_lower = key.to_lowercase();
    if !contains_secret_name(&key_lower) {
        return None;
    }
    let (value_pos, kind) = parse_separator(chars, key_end)?;
    if !has_value_at(chars, value_pos) {
        return None;
    }
    if kind == SepKind::Colon {
        // TS `NOT_A_MESSAGE`: `…Error:` is a message, and a key right after
        // `/` ending at `:` is the last part of a file path.
        if key_lower.ends_with("error")
            || key_lower.ends_with("exception")
            || key_lower.ends_with("warning")
        {
            return None;
        }
        if pos > 0 && chars[pos - 1] == '/' {
            return None;
        }
        if dots > 0 {
            return None;
        }
    }
    let end = consume_free_value(chars, value_pos, &key_lower);
    let mut replacement: Vec<char> = chars[pos..key_end].to_vec();
    replacement.push('=');
    replacement.push(REDACTED_MARK);
    Some((end, replacement))
}

/// TS `KEYED_SECRET`: `key=value`, `"key": value`, `key => value`,
/// `--key value`. Bare replacements normalize the separator to `=`;
/// quoted replacements keep the key, quote and separator as written.
fn rule_keyed_secret(chars: &[char]) -> Vec<char> {
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        let key_start_ok = i == 0 || !is_key_char(chars[i - 1]);
        if key_start_ok {
            if quote_seq_at(chars, i).is_some()
                && let Some((end, replacement)) = try_quoted_key(chars, i)
            {
                out.extend(replacement);
                i = end;
                continue;
            }
            if let Some((end, replacement)) = try_bare_key(chars, i) {
                out.extend(replacement);
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// TS `URL_CREDENTIALS`: the password in `scheme://user:password@host`.
/// The password runs to the last `@` before a URL-stop char (so it may hold
/// `/`, `#` and `@`); a quote-bearing password uses the short first-`@`
/// alternative. A digit run ending at a URL boundary is a port, not a
/// password, and a Windows drive after `://` is left alone.
fn rule_url_credentials(chars: &[char]) -> Vec<char> {
    let is_url_stop =
        |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '\\' | '`');
    let is_url_end = |c: char| {
        is_url_stop(c) || matches!(c, ',' | ';' | ')' | ']' | '}' | '&' | '/' | '?' | '#')
    };
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if starts_with_at(chars, i, "://") {
            let start = i + 3;
            // Windows drive: `://C:\…` is not a URL with credentials.
            let drive = chars.get(start).is_some_and(|c| c.is_ascii_alphabetic())
                && chars.get(start + 1) == Some(&':')
                && matches!(chars.get(start + 2), Some('\\') | Some('/'));
            if drive {
                out.push(chars[i]);
                i += 1;
                continue;
            }
            // Last `@` before a URL-stop char; fall back to the first `@`
            // within 128 chars before whitespace (quoted password). A
            // following `://` ends the run (`urlRun` in TS), so adjacent
            // connection strings are read one at a time.
            let next_scheme = find_subslice(chars, start, &[':', '/', '/']).unwrap_or(chars.len());
            let mut seg_end = start;
            while seg_end < chars.len() && seg_end < next_scheme && !is_url_stop(chars[seg_end]) {
                seg_end += 1;
            }
            let mut at = (start..seg_end).rev().find(|&p| chars[p] == '@');
            if at.is_none() {
                let mut ws_end = start.min(next_scheme);
                while ws_end < chars.len() && ws_end < next_scheme && !chars[ws_end].is_whitespace()
                {
                    ws_end += 1;
                }
                at = (start..ws_end.min(start + 128)).find(|&p| chars[p] == '@');
            }
            if let Some(at) = at {
                let colon = (start..at).find(|&p| chars[p] == ':');
                if let Some(colon) = colon {
                    let user_ok = (start..colon).all(|p| !is_url_end(chars[p]));
                    // Port exception (TS lookahead after the digit run).
                    let mut j = colon + 1;
                    let digits_start = j;
                    while j < chars.len() && chars[j].is_ascii_digit() {
                        j += 1;
                    }
                    let digit_len = j - digits_start;
                    let mut k = j;
                    while k < chars.len() && matches!(chars[k], '.' | ':' | '!') {
                        k += 1;
                    }
                    let mut is_port = false;
                    if (1..=5).contains(&digit_len) && digit_len > 0 {
                        if k >= chars.len()
                            || is_url_stop(chars[k])
                            || chars[k] == '/'
                            || chars[k] == '?'
                            || chars[k] == '#'
                        {
                            is_port = true;
                        } else if matches!(chars[k], ',' | ';' | ')' | ']' | '}' | '&') {
                            let mut m = k + 1;
                            let mut followed_by_at = false;
                            while m < chars.len()
                                && !is_url_stop(chars[m])
                                && !matches!(chars[m], '/' | '?' | '#')
                            {
                                if chars[m] == '@' {
                                    followed_by_at = true;
                                    break;
                                }
                                m += 1;
                            }
                            is_port = !followed_by_at;
                        }
                    }
                    let already = chars.get(colon + 1) == Some(&REDACTED_MARK);
                    if user_ok && !is_port && !already && at > colon + 1 {
                        out.extend_from_slice(&chars[i..=colon]);
                        out.push(REDACTED_MARK);
                        out.push('@');
                        i = at + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Share path match at `pos`: plain `/p/` or `/api/v1/pages/shared/`, or the
/// percent-encoded forms (TS `sharePath` with `\/` or `%2F`).
/// Returns the index just past the path (token start).
fn share_path_end(chars: &[char], pos: usize) -> Option<usize> {
    let lower_at = |p: usize, pat: &str| -> bool {
        pat.chars().enumerate().all(|(k, pc)| {
            chars
                .get(p + k)
                .is_some_and(|c| c.to_ascii_lowercase() == pc)
        })
    };
    if starts_with_at(chars, pos, "/api/v1/pages/shared/") {
        return Some(pos + "/api/v1/pages/shared/".len());
    }
    if starts_with_at(chars, pos, "/p/") {
        return Some(pos + 3);
    }
    // Encoded: segments joined by %2F (case-insensitive).
    let seg = |p: usize, word: &str| -> Option<usize> {
        if lower_at(p, &format!("%2f{word}%2f")) {
            Some(p + 1 + 2 + word.len() + 1 + 2)
        } else {
            None
        }
    };
    let mut p = pos;
    for word in ["api", "v1", "pages", "shared"] {
        match seg(p, word) {
            Some(next) => p = next,
            None => break,
        }
        if word == "shared" {
            return Some(p);
        }
    }
    if lower_at(p, "%2fp%2f") {
        return Some(p + 6);
    }
    None
}

/// Token run for a share link (TS `SHARE_TOKEN`): stop chars end it, and a
/// `%` only counts as `%XX` when it does not encode `/ ? # &`.
fn share_token_end(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace()
            || matches!(
                c,
                '/' | '?'
                    | '#'
                    | '&'
                    | '"'
                    | '\''
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | ','
                    | ';'
                    | ':'
                    | '`'
            )
        {
            break;
        }
        if c == '%' {
            // Optional repeated `25` then a hex pair that must not be
            // an encoded delimiter; otherwise the token ends here.
            let mut j = i + 1;
            while starts_with_at(chars, j, "25") {
                j += 2;
            }
            let pair: String = chars[j..(j + 2).min(chars.len())]
                .iter()
                .map(|c| c.to_ascii_uppercase())
                .collect();
            let forbidden = matches!(pair.as_str(), "2F" | "3F" | "23" | "26");
            let hex_ok = pair.len() == 2 && pair.chars().all(|c| c.is_ascii_hexdigit());
            if forbidden || !hex_ok {
                break;
            }
            i = j + 2;
            continue;
        }
        i += 1;
    }
    i
}

/// Whether the text before `context_pos` lets a share path start there
/// (TS `shareLink` context): start of text, a char a path segment cannot
/// hold, or the end of an `origin` (`://host`, plain or percent-encoded).
fn share_context_ok(chars: &[char], context_pos: usize) -> bool {
    if context_pos == 0 {
        return true;
    }
    let prev = chars[context_pos - 1];
    let excluded = |c: char| is_word_char(c) || matches!(c, '.' | '~' | '%' | '/' | '-');
    if !excluded(prev) {
        return true;
    }
    // Plain origin: `://` + host run [^/\s?#]* ending at context_pos.
    let mut i = context_pos;
    while i > 0 && !matches!(chars[i - 1], '/' | '?' | '#') && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    if i >= 3 && chars[i - 3] == ':' && chars[i - 2] == '/' && chars[i - 1] == '/' {
        return true;
    }
    // Encoded origin: `%3A` + two `%2F` + host run ending at context_pos
    // (case-insensitive; host chars exclude `/` whitespace `?` `#` `%`).
    let lower_at = |p: usize, pat: &str| -> bool {
        pat.chars().enumerate().all(|(k, pc)| {
            chars
                .get(p + k)
                .is_some_and(|c| c.to_ascii_lowercase() == pc)
        })
    };
    let mut j = context_pos;
    while j > 0 && !matches!(chars[j - 1], '/' | '?' | '#' | '%') && !chars[j - 1].is_whitespace() {
        j -= 1;
    }
    if j >= 9 && lower_at(j - 9, "%3a%2f%2f") {
        return true;
    }
    let _ = lower_at;
    false
}

/// Optional locale segment right before `pos` (`/en`, `/en-US`, either plain
/// or `%2F`-encoded): returns the segment start, or `pos` when absent.
fn locale_start(chars: &[char], pos: usize) -> usize {
    // Find the last separator (`/` or `%2F`) before pos; segment is after it.
    let mut sep_start: Option<usize> = None;
    let mut sep_len = 0usize;
    let mut i = 0;
    while i < pos {
        if chars[i] == '/' {
            sep_start = Some(i);
            sep_len = 1;
        } else if i + 2 < pos
            && chars[i] == '%'
            && chars[i + 1].eq_ignore_ascii_case(&'2')
            && chars[i + 2].eq_ignore_ascii_case(&'f')
        {
            sep_start = Some(i);
            sep_len = 3;
        }
        i += 1;
    }
    let Some(ss) = sep_start else {
        return pos;
    };
    let seg: String = chars[ss + sep_len..pos].iter().collect();
    let seg_lower = seg.to_lowercase();
    let is_locale = {
        let bytes = seg_lower.as_bytes();

        bytes.len() >= 2
            && bytes[..2].iter().all(|b| b.is_ascii_lowercase())
            && (bytes.len() == 2
                || (bytes.len() >= 5
                    && bytes[2] == b'-'
                    && bytes[3..].iter().all(|b| b.is_ascii_lowercase())
                    && bytes.len() - 3 <= 4))
    };
    if is_locale { ss } else { pos }
}

/// TS `PAGE_SHARE_LINK`: a shared page's link token is its only credential.
fn rule_page_share_link(chars: &[char]) -> Vec<char> {
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if let Some(token_start) = share_path_end(chars, i) {
            let token_end = share_token_end(chars, token_start);
            if token_end > token_start {
                let ctx = locale_start(chars, i);
                if share_context_ok(chars, ctx) {
                    out.extend_from_slice(&chars[i..token_start]);
                    out.push(REDACTED_MARK);
                    i = token_end;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn is_email_local(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
}

fn is_email_domain(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '-')
}

/// Try an email at `pos` (TS `EMAIL`): local run, `@`, domain run with a
/// dot and a TLD of at least two letters. Returns the match end.
fn email_end_at(chars: &[char], pos: usize) -> Option<usize> {
    let mut i = pos;
    while i < chars.len() && is_email_local(chars[i]) {
        i += 1;
    }
    if i == pos || chars.get(i) != Some(&'@') {
        return None;
    }
    let domain_start = i + 1;
    let mut j = domain_start;
    while j < chars.len() && is_email_domain(chars[j]) {
        j += 1;
    }
    if j == domain_start {
        return None;
    }
    // First dot whose following letters run is at least 2 long.
    let mut d = domain_start + 1;
    while d < j {
        if chars[d] == '.' {
            let tld_start = d + 1;
            let mut t = tld_start;
            while t < j && chars[t].is_alphabetic() {
                t += 1;
            }
            if t - tld_start >= 2 {
                return Some(t);
            }
        }
        d += 1;
    }
    None
}

/// TS `EMAILS`: each address becomes one `[Redacted]`; adjacent addresses
/// (`net+other@…` style) are read as consecutive matches.
fn rule_emails(chars: &[char]) -> Vec<char> {
    if !chars.contains(&'@') {
        return chars.to_vec();
    }
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    let mut prev_end: Option<usize> = None;
    while i < chars.len() {
        let run_start = i == 0 || !is_email_local(chars[i - 1]) || prev_end == Some(i);
        if run_start && let Some(end) = email_end_at(chars, i) {
            out.push(REDACTED_MARK);
            prev_end = Some(end);
            i = end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn is_bare_secret_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn is_short_key(part: &str) -> bool {
    // TS `SHORT_KEY = /^[acs]k_[A-Za-z0-9]+$/`
    let b = part.as_bytes();
    b.len() > 3
        && matches!(b[0], b'a' | b'c' | b's')
        && b[1] == b'k'
        && b[2] == b'_'
        && b[3..].iter().all(|c| c.is_ascii_alphanumeric())
}

/// TS `redactBareKey`: after a two-letter prefix, `-`/`_` belong to a key
/// only when a digit or capital shows it is random; otherwise each
/// `-`-separated part is a key only when it is a prefix plus one letter run.
fn redact_bare_key(candidate: &str) -> String {
    let short_prefix = candidate.len() >= 3
        && matches!(candidate.as_bytes()[0], b'a' | b'c' | b's')
        && candidate.as_bytes()[1] == b'k'
        && candidate.as_bytes()[2] == b'_';
    let tail = if candidate.len() >= 3 {
        &candidate[3..]
    } else {
        ""
    };
    if !short_prefix
        || tail
            .bytes()
            .any(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        || !tail.bytes().any(|b| b == b'_' || b == b'-')
    {
        return REDACTED_MARK.to_string();
    }
    candidate
        .split('-')
        .map(|part| {
            if is_short_key(part) {
                REDACTED_MARK.to_string()
            } else {
                part.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// A bare-secret candidate starting at `pos` (TS `BARE_SECRET`):
/// `sk-`+8 or `sk_`+8 (prev not alnum / word boundary) or `[ac]k_`+1.
/// Returns (end, replacement) with trailing `-` trimmed per `\b`.
fn try_bare_secret(chars: &[char], pos: usize) -> Option<(usize, Vec<char>)> {
    let prev = if pos == 0 { None } else { Some(chars[pos - 1]) };
    let prev_alnum = prev.is_some_and(|c| c.is_ascii_alphanumeric());
    let prev_word = prev.is_some_and(is_word_char);
    let prefix_len = if (starts_with_at(chars, pos, "sk-") && !prev_alnum)
        || (starts_with_at(chars, pos, "sk_") && !prev_word)
        || ((starts_with_at(chars, pos, "ak_") || starts_with_at(chars, pos, "ck_")) && !prev_word)
    {
        3
    } else {
        return None;
    };
    let is_sk = starts_with_at(chars, pos, "sk-") || starts_with_at(chars, pos, "sk_");
    let mut end = pos + prefix_len;
    while end < chars.len() && is_bare_secret_char(chars[end]) {
        end += 1;
    }
    // `\b` backtrack: a trailing `-` cannot end the candidate.
    while end > pos + prefix_len && chars[end - 1] == '-' {
        end -= 1;
    }
    let tail_len = end - (pos + prefix_len);
    if is_sk && tail_len < 8 {
        return None;
    }
    if !is_sk && tail_len < 1 {
        return None;
    }
    let candidate: String = chars[pos..end].iter().collect();
    Some((end, redact_bare_key(&candidate).chars().collect()))
}

/// A JWT-ish candidate starting at `pos` (TS `BARE_SECRET_CANDIDATE` JWT
/// branch): `eyJ` + run, optionally `.seg.seg`. A dotted candidate is one
/// redaction; an undotted one keeps everything outside an inner bare key.
fn try_jwt_candidate(chars: &[char], pos: usize) -> Option<(usize, Vec<char>)> {
    if pos > 0 && chars[pos - 1].is_ascii_alphanumeric() {
        return None;
    }
    if !starts_with_at(chars, pos, "eyJ") {
        return None;
    }
    let mut end = pos + 3;
    while end < chars.len() && is_bare_secret_char(chars[end]) {
        end += 1;
    }
    if end == pos + 3 {
        return None;
    }
    // Optional `.seg.seg` (TS requires both segments for the dotted form).
    let mut dotted_end = None;
    if chars.get(end) == Some(&'.') {
        let mut j = end + 1;
        while j < chars.len() && is_bare_secret_char(chars[j]) {
            j += 1;
        }
        if j > end + 1 && chars.get(j) == Some(&'.') {
            let mut k = j + 1;
            while k < chars.len() && is_bare_secret_char(chars[k]) {
                k += 1;
            }
            if k > j + 1 {
                dotted_end = Some(k);
            }
        }
    }
    if let Some(end) = dotted_end {
        return Some((end, vec![REDACTED_MARK]));
    }
    // Undotted: trim trailing `-` per `\b`, then redact inner bare keys.
    let mut trimmed = end;
    while trimmed > pos + 3 && chars[trimmed - 1] == '-' {
        trimmed -= 1;
    }
    let mut replacement: Vec<char> = Vec::new();
    let mut i = pos;
    while i < trimmed {
        if let Some((inner_end, inner_replacement)) = try_bare_secret(chars, i) {
            replacement.extend(inner_replacement);
            i = inner_end;
        } else {
            replacement.push(chars[i]);
            i += 1;
        }
    }
    Some((trimmed, replacement))
}

/// TS `BARE_SECRET_CANDIDATE`: failed JWT headers are consumed once, with
/// keys inside them still redacted.
fn rule_bare_secrets(chars: &[char]) -> Vec<char> {
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if let Some((end, replacement)) = try_bare_secret(chars, i) {
            out.extend(replacement);
            i = end;
            continue;
        }
        if starts_with_at(chars, i, "eyJ")
            && let Some((end, replacement)) = try_jwt_candidate(chars, i)
        {
            out.extend(replacement);
            i = end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn rule_windows_profile(chars: &[char]) -> Vec<char> {
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if let Some(end) = windows_profile_end(chars, i) {
            out.push(USER_MARK);
            i = end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn rule_posix_profile(chars: &[char]) -> Vec<char> {
    let mut out: Vec<char> = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if let Some(end) = posix_profile_end(chars, i) {
            out.push('/');
            out.push(USER_MARK);
            i = end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Redact secrets embedded in free text (TS `redactSensitiveText`).
///
/// Rule order is the contract: echoed header values, keyed secrets, Bearer,
/// URL credentials, page share links, emails, bare keys/JWTs, profile paths.
/// A redaction can complete a shape an earlier rule looks for, so the rules
/// cycle until a whole round changes nothing (cap: 8 rounds per rule).
type RuleFn = fn(&[char]) -> Vec<char>;

pub fn redact_sensitive_text(text: &str) -> String {
    let rules: [RuleFn; 9] = [
        rule_invalid_header_value,
        rule_keyed_secret,
        rule_bearer,
        rule_url_credentials,
        rule_page_share_link,
        rule_emails,
        rule_bare_secrets,
        rule_windows_profile,
        rule_posix_profile,
    ];
    let mut redacted = normalize_markers(&to_chars(text));
    let mut settled = 0usize;
    let mut step = 0usize;
    while settled < rules.len() && step < rules.len() * MAX_ROUNDS {
        let next = rules[step % rules.len()](&redacted);
        settled = if next == redacted { settled + 1 } else { 0 };
        redacted = next;
        step += 1;
    }
    redacted
        .iter()
        .map(|c| match *c {
            REDACTED_MARK => REDACTED.to_string(),
            USER_MARK => USER.to_string(),
            other => other.to_string(),
        })
        .collect()
}

pub(crate) fn is_token_budget_key(key: &str) -> bool {
    let normalized: String = key
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
        .collect();
    let squashed: String = normalized.chars().filter(|c| *c != '_').collect();
    TOKEN_BUDGET_KEYS.contains(&squashed.as_str())
}

/// TS budget bypass: only a non-negative safe-integer number is kept in a
/// token-budget field; strings and containers may be secrets.
fn is_budget_number(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                u < (1u64 << 53)
            } else if let Some(i) = n.as_i64() {
                (0..=(1i64 << 53) - 1).contains(&i)
            } else if let Some(f) = n.as_f64() {
                f.is_finite() && f.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&f)
            } else {
                false
            }
        }
        _ => false,
    }
}

fn should_redact_json_key(key: &str, value: &serde_json::Value) -> bool {
    if is_token_budget_key(key) && is_budget_number(value) {
        return false;
    }
    key_is_sensitive(key)
}

/// Redact a structured JSON value (TS `redactValue` over bindings):
/// sensitive keys become `[Redacted]`, strings run through
/// [`redact_sensitive_text`], numbers/bools/null pass through.
/// JSON values are acyclic, so the TS `[Circular]` case cannot arise.
pub fn redact_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(redact_sensitive_text(s)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(redact_value).collect())
        }
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, nested) in map {
                let redacted = if should_redact_json_key(key, nested) {
                    serde_json::Value::String(REDACTED.to_string())
                } else {
                    redact_value(nested)
                };
                out.insert(key.clone(), redacted);
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Redact a bindings object (TS `redactBindings`).
pub fn redact_bindings(
    bindings: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    match redact_value(&serde_json::Value::Object(bindings.clone())) {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, Value, json};

    fn bindings(v: Value) -> Map<String, Value> {
        match redact_value(&v) {
            Value::Object(map) => map,
            other => panic!("expected object, got {other:?}"),
        }
    }

    #[test]
    fn redacts_structured_secret_and_content_keys() {
        let out = bindings(json!({
            "user.id": "user-1",
            "email": "person@example.com",
            "authorization": "Bearer abc",
            "cookie": "session=abc",
            "prompt": "do not log",
            "messages": [{"role": "user", "content": "hi"}],
            "body": {"text": "payload"},
            "query": {"q": "search"},
            "apiKey": "sk-live-value",
            "nested": {"password": "hunter2", "token": "abc", "safe": true}
        }));
        assert_eq!(out["user.id"], json!("user-1"));
        for key in [
            "email",
            "authorization",
            "cookie",
            "prompt",
            "messages",
            "body",
            "query",
            "apiKey",
        ] {
            assert_eq!(out[key], json!(REDACTED), "{key}");
        }
        assert_eq!(
            out["nested"],
            json!({"password": REDACTED, "token": REDACTED, "safe": true})
        );
    }

    #[test]
    fn redacts_content_keys_at_any_depth() {
        let keys = [
            "content",
            "text",
            "blocks",
            "parts",
            "input",
            "output",
            "stdout",
            "stderr",
            "arguments",
            "transcript",
            "completion",
            "html",
            "markdown",
        ];
        let mut payload = Map::new();
        for key in keys {
            payload.insert(key.to_string(), json!(format!("private {key}")));
        }
        let mut root = payload.clone();
        root.insert("Stdout".to_string(), json!("private Stdout"));
        let mut tool = Map::new();
        tool.insert("name".to_string(), json!("shell"));
        for (k, v) in &payload {
            tool.insert(k.clone(), v.clone());
        }
        root.insert("nested".to_string(), json!({"tool": tool}));
        let out = bindings(Value::Object(root));
        for key in keys {
            assert_eq!(out[key], json!(REDACTED), "{key}");
        }
        assert_eq!(out["Stdout"], json!(REDACTED));
        assert!(!serde_json::to_string(&out).unwrap().contains("private"));
    }

    #[test]
    fn keeps_metadata_fields_that_only_contain_a_content_key() {
        let out = bindings(json!({
            "output.chars": 120,
            "stdout.bytes": 4,
            "text.length": 9,
            "content.type": "text/plain",
            "input.items": 30
        }));
        assert_eq!(out["output.chars"], json!(120));
        assert_eq!(out["stdout.bytes"], json!(4));
        assert_eq!(out["text.length"], json!(9));
        assert_eq!(out["content.type"], json!("text/plain"));
        assert_eq!(out["input.items"], json!(30));
    }

    #[test]
    fn treats_one_list_of_names_as_secret_in_structured_keys() {
        let out = bindings(json!({
            "passwd": "fixture",
            "my_api_key": "fixture",
            "x-api-key": "fixture",
            "sessionCookie": "fixture",
            "userCredential": "fixture",
            "attempt": 2
        }));
        for key in [
            "passwd",
            "my_api_key",
            "x-api-key",
            "sessionCookie",
            "userCredential",
        ] {
            assert_eq!(out[key], json!(REDACTED), "{key}");
        }
        assert_eq!(out["attempt"], json!(2));
    }

    #[test]
    fn preserves_numeric_token_budgets() {
        let out = bindings(json!({
            "requestedMaxTokens": 2048,
            "configuredMaxTokens": 32768,
            "fixedTokens": 5000,
            "protectedTokens": 2000,
            "protectedToolStepTokens": 1000,
            "nested": {"effective_max_tokens": 512},
            "items": [{"effectiveMaxTokens": 0, "accessToken": 1234}],
            "token": 1234,
            "prompt": "fixture content"
        }));
        assert_eq!(out["requestedMaxTokens"], json!(2048));
        assert_eq!(out["configuredMaxTokens"], json!(32768));
        assert_eq!(out["fixedTokens"], json!(5000));
        assert_eq!(out["protectedTokens"], json!(2000));
        assert_eq!(out["protectedToolStepTokens"], json!(1000));
        assert_eq!(out["nested"], json!({"effective_max_tokens": 512}));
        assert_eq!(
            out["items"],
            json!([{"effectiveMaxTokens": 0, "accessToken": REDACTED}])
        );
        assert_eq!(out["token"], json!(REDACTED));
        assert_eq!(out["prompt"], json!(REDACTED));
    }

    #[test]
    fn redacts_non_count_values_in_budget_fields() {
        let values: Vec<Value> = vec![
            json!("fixture-secret"),
            json!({"apiKey": "fixture-secret"}),
            json!(["fixture-secret"]),
            Value::Null,
            json!(-1),
            json!(0.5),
            json!(9007199254740993u64),
        ];
        for value in values {
            let out = bindings(json!({
                "requestedMaxTokens": value,
                "effectiveMaxTokens": value
            }));
            assert_eq!(out["requestedMaxTokens"], json!(REDACTED), "{value}");
            assert_eq!(out["effectiveMaxTokens"], json!(REDACTED), "{value}");
        }
    }

    #[test]
    fn redact_bindings_api_and_embedded_string_secrets() {
        let input: Map<String, Value> = json!({
            "detail": "token=binding-secret",
            "nested": {"note": "Bearer bindingsecret"}
        })
        .as_object()
        .unwrap()
        .clone();
        let out = redact_bindings(&input);
        assert_eq!(out["detail"], json!("token=[Redacted]"));
        assert_eq!(out["nested"], json!({"note": "Bearer [Redacted]"}));
    }

    #[test]
    fn redacts_secrets_embedded_in_free_text() {
        let out = redact_sensitive_text(
            "user person@example.com used Bearer supersecret and token=abc123",
        );
        assert!(out.contains(REDACTED), "{out}");
        assert!(!out.contains("person@example.com"), "{out}");
        assert!(!out.contains("supersecret"), "{out}");
        assert!(!out.contains("abc123"), "{out}");
    }

    #[test]
    fn redacts_quoted_json_credential_fields() {
        let out = redact_sensitive_text(
            "{\"password\":\"hunter2\",\"token\":\"abc\",\"authorization\":\"Bearer secret\"}",
        );
        assert!(!out.contains("hunter2"), "{out}");
        assert!(!out.contains("\"token\":\"abc\""), "{out}");
        assert!(!out.contains("Bearer secret"), "{out}");
        assert!(out.contains("\"password\":\"[Redacted]\""), "{out}");
        assert!(out.contains("\"token\":\"[Redacted]\""), "{out}");
        assert!(out.contains("\"authorization\":\"[Redacted]\""), "{out}");
    }

    #[test]
    fn redacts_quoted_json_fields_whose_names_contain_a_secret_name() {
        let out = redact_sensitive_text(
            "Raw body: {\"access_token\":\"fixture-a\",\"refresh_token\":\"fixture-r\",\"client_secret\":\"fixture-s\",\"x-api-key\":\"fixture-k\",\"client_id\":\"public-id\"}",
        );
        assert_eq!(
            out,
            "Raw body: {\"access_token\":\"[Redacted]\",\"refresh_token\":\"[Redacted]\",\"client_secret\":\"[Redacted]\",\"x-api-key\":\"[Redacted]\",\"client_id\":\"public-id\"}"
        );
    }

    #[test]
    fn redacts_secret_fields_in_json_embedded_in_a_json_string() {
        let out = redact_sensitive_text("{\\\"password\\\":\\\"hunter2secret\\\"}");
        assert_eq!(out, "{\\\"password\\\":\\\"[Redacted]\\\"}");
        let embedded = serde_json::json!({
            "body": serde_json::json!({"user": "u1", "token": "fixture one"}).to_string()
        })
        .to_string();
        // The workspace enables serde_json `preserve_order`, so the
        // embedded object keeps its written key order (`user`
        // before `token`), and the redactor preserves it too.
        assert_eq!(
            redact_sensitive_text(&embedded),
            "{\"body\":\"{\\\"user\\\":\\\"u1\\\",\\\"token\\\":\\\"[Redacted]\\\"}\"}"
        );
    }

    #[test]
    fn redacts_header_credentials_in_free_text() {
        for header in [
            "Authorization: Basic ZmFrZTpmaXh0dXJl",
            "Authorization: token fixturesecret",
            "proxy-authorization=Digest fixture-credential",
            "x-api-key: fixture-credential",
            "X-API-KEY=fixture-credential",
        ] {
            let out = redact_sensitive_text(&format!("request failed with {header} attached"));
            assert!(out.contains("=[Redacted] attached"), "{header} -> {out}");
            assert!(!out.contains("ZmFrZTpmaXh0dXJl"), "{out}");
            assert!(!out.contains("fixture-credential"), "{out}");
        }
    }

    #[test]
    fn redacts_the_credential_after_any_authorization_scheme() {
        for (text, expected) in [
            (
                "Authorization: Negotiate hunter2secret",
                "Authorization=[Redacted]",
            ),
            (
                "Authorization: ApiKey hunter2secret",
                "Authorization=[Redacted]",
            ),
            (
                "Authorization: Digest username=\"fixture\", realm=\"fixture realm\", response=\"hunter2secret\" sent",
                "Authorization=[Redacted] sent",
            ),
        ] {
            assert_eq!(redact_sensitive_text(text), expected, "{text}");
        }
    }

    #[test]
    fn redacts_cookies_and_every_secret_like_name_in_free_text() {
        for (text, expected) in [
            ("Cookie: session=hunter2secret", "Cookie=[Redacted]"),
            (
                "Cookie: theme=dark; session=hunter2secret was rejected",
                "Cookie=[Redacted] was rejected",
            ),
            (
                "Cookie: sid=fixture; csrf_token=fixture; session=hunter2secret sent",
                "Cookie=[Redacted] sent",
            ),
            (
                "Cookie: session_token=fixture; theme=dark; sid=hunter2secret",
                "Cookie=[Redacted]",
            ),
            (
                "Cookie: csrftoken=fixture; sid=hunter2secret was rejected",
                "Cookie=[Redacted] was rejected",
            ),
            (
                "Authorization: Digest token=fixture, response=hunter2secret",
                "Authorization=[Redacted]",
            ),
            (
                "Cookie: sid=fixture,token=fixture; id=hunter2secret",
                "Cookie=[Redacted]",
            ),
            (
                "Cookie: token=\"fixture\"; sid=hunter2secret",
                "Cookie=[Redacted]",
            ),
            (
                "Authorization: Negotiate fixture, password=Basic hunter2secret",
                "Authorization=[Redacted]",
            ),
            (
                "Set-Cookie: session=hunter2secret; Path=/; HttpOnly",
                "Set-Cookie=[Redacted] HttpOnly",
            ),
            ("passwd=hunter2secret", "passwd=[Redacted]"),
            ("credential=hunter2secret", "credential=[Redacted]"),
        ] {
            assert_eq!(redact_sensitive_text(text), expected, "{text}");
        }
    }

    #[test]
    fn redacts_echoed_header_values() {
        let fixed = "Headers.append: \"[Redacted]\" is an invalid header value.";
        for message in [
            "Headers.append: \"fake pasted snippet\nPGPASSWORD=fake-value\" is an invalid header value.",
            "Headers.append: \"fake pasted snippet\nPGPASSWORD=fake-value",
            "Headers.append: \"fake \"quoted\" snippet\" is an invalid header value.",
        ] {
            assert_eq!(redact_sensitive_text(message), fixed, "{message:?}");
        }
    }

    #[test]
    fn redacts_bare_api_keys_and_jwts_in_free_text() {
        let out = redact_sensitive_text(
            "key sk-live-1234567890abcdef and sk_1234567890abcdef jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signaturepart ak_secretvaluehere",
        );
        assert!(out.contains(REDACTED), "{out}");
        assert!(!out.contains("sk-live-1234567890abcdef"), "{out}");
        assert!(!out.contains("sk_1234567890abcdef"), "{out}");
        assert!(!out.contains("eyJhbGciOiJIUzI1NiJ9"), "{out}");
        assert!(!out.contains("ak_secretvaluehere"), "{out}");
    }

    #[test]
    fn preserves_non_random_prefixed_names_and_failed_jwt_headers() {
        for (text, expected) in [
            ("eyJ-header.payload", "eyJ-header.payload"),
            ("eyJ-header-ak_fixture", "eyJ-header-[Redacted]"),
            (
                "ck_orders_amount_positive sk_customer_id",
                "ck_orders_amount_positive sk_customer_id",
            ),
            ("task-1234 is a word", "task-1234 is a word"),
        ] {
            assert_eq!(redact_sensitive_text(text), expected, "{text}");
        }
    }

    #[test]
    fn keeps_non_email_candidates_and_redacts_adjacent_emails() {
        assert_eq!(
            redact_sensitive_text(
                "a.b.c a-b-c (first.last+tag@example.com), next@example.net+other@example.org"
            ),
            "a.b.c a-b-c ([Redacted]), [Redacted][Redacted]"
        );
    }

    #[test]
    fn redacts_the_password_in_a_connection_string() {
        for (text, expected) in [
            (
                "postgres://app:hunter2secret@localhost:5432/db",
                "postgres://app:[Redacted]@localhost:5432/db",
            ),
            (
                "postgres://app:hunter2secret@db:5432",
                "postgres://app:[Redacted]@db:5432",
            ),
            (
                "postgres://app:hunter2secret@10.0.0.5",
                "postgres://app:[Redacted]@10.0.0.5",
            ),
            ("redis://:pw@redis:6379", "redis://:[Redacted]@redis:6379"),
            (
                "DATABASE_URL=postgres://app:hunter2secret@localhost:5432/db",
                "DATABASE_URL=postgres://app:[Redacted]@localhost:5432/db",
            ),
            (
                "postgres://app:Secr3t!xyz@db.example.com:5432/db",
                "postgres://app:[Redacted]@db.example.com:5432/db",
            ),
            (
                "amqp://guest:p@ss!w0rd@[::1]:5672/vhost",
                "amqp://guest:[Redacted]@[::1]:5672/vhost",
            ),
            (
                "mysql://app:pa/ss#w0rd@db/app",
                "mysql://app:[Redacted]@db/app",
            ),
            (
                "postgres://app:Adm1n@2024#Prod@db:5432/app",
                "postgres://app:[Redacted]@db:5432/app",
            ),
            (
                "mysql://app:p@ss,w0rd@db.example.com/app",
                "mysql://app:[Redacted]@db.example.com/app",
            ),
            (
                "postgres://app:)hunter2secret@my_db",
                "postgres://app:[Redacted]@my_db",
            ),
            (
                "postgres://app:pa\"ss@db/app failed",
                "postgres://app:[Redacted]@db/app failed",
            ),
            (
                "cannot reach postgres://app:p@ss@db: timeout",
                "cannot reach postgres://app:[Redacted]@db: timeout",
            ),
            (
                "amqp://app:hunter2secret@mq1:5672,amqp://app:hunter3secret@mq2:5672",
                "amqp://app:[Redacted]@mq1:5672,amqp://app:[Redacted]@mq2:5672",
            ),
            (
                "postgres://app:hunter2secret@db1:5432,db2:5432/app?target_session_attrs=any",
                "postgres://app:[Redacted]@db1:5432,db2:5432/app?target_session_attrs=any",
            ),
            (
                "{\"cache\":\"redis://:hunter2secret@cache:6379\",\"owner\":\"team\"}",
                "{\"cache\":\"redis://:[Redacted]@cache:6379\",\"owner\":\"team\"}",
            ),
            // Ports are not passwords.
            ("postgres://db:5432/app", "postgres://db:5432/app"),
            ("http://host:8080/path", "http://host:8080/path"),
        ] {
            assert_eq!(redact_sensitive_text(text), expected, "{text}");
        }
    }

    #[test]
    fn redacts_a_shared_pages_link_anywhere_in_text() {
        let token = "Zm9vYmFyZm9vYmFyZm9vYmFyZm9vYmFyZm9vYmFyZm9";
        let text = format!(
            "Failed to open https://app.example.com/p/q3-plan-{token}: 404\n    at GET /api/v1/pages/shared/{token}?x=1 (fetch)\nnext=https://a.example/go?to=https://b.example/p/plan-{token}#top \"/p/{token}\" /app/p/page1 src/p/index.ts"
        );
        let expected = "Failed to open https://app.example.com/p/[Redacted]: 404\n    at GET /api/v1/pages/shared/[Redacted]?x=1 (fetch)\nnext=https://a.example/go?to=https://b.example/p/[Redacted]#top \"/p/[Redacted]\" /app/p/page1 src/p/index.ts";
        assert_eq!(redact_sensitive_text(&text), expected);
    }

    #[test]
    fn redacts_user_profile_paths_in_free_text() {
        assert_eq!(
            redact_sensitive_text("cannot open /home/example-user/app.db"),
            "cannot open /[user]/app.db"
        );
        assert_eq!(
            redact_sensitive_text("cannot open /Users/example-user/app.db"),
            "cannot open /[user]/app.db"
        );
        assert_eq!(
            redact_sensitive_text("cannot open C:\\Users\\example-user\\app.db"),
            "cannot open [user]\\app.db"
        );
    }

    #[test]
    fn redaction_is_idempotent_and_stray_marks_become_replacement() {
        for text in [
            "token=abc123 Bearer supersecret person@example.com",
            "postgres://app:hunter2secret@db:5432/db",
            "{\"password\":\"hunter2\"}",
            "Cookie: session=hunter2secret was rejected",
            "cannot open /home/example-user/app.db",
            "key sk-live-1234567890abcdef",
        ] {
            let once = redact_sensitive_text(text);
            assert_eq!(redact_sensitive_text(&once), once, "not idempotent: {text}");
        }
        assert_eq!(
            redact_sensitive_text("a\u{FDD0}b\u{FDD1}c"),
            "a\u{FFFD}b\u{FFFD}c"
        );
        assert_eq!(
            redact_sensitive_text("already [Redacted] and [user]"),
            "already [Redacted] and [user]"
        );
    }

    #[test]
    fn redacts_an_escaped_value_too_long_to_be_read_as_closed() {
        let secret = format!("sk{}", "A1b2".repeat(600));
        let cleaned = redact_sensitive_text(&format!(
            "{{\\\"password\\\":\\\"{secret}\\\",\\\"code\\\":1}}"
        ));
        assert!(!cleaned.contains(&secret[..12]), "{cleaned}");
        assert!(!cleaned.contains(&secret[secret.len() - 12..]), "{cleaned}");
        assert!(cleaned.contains(REDACTED), "{cleaned}");
        assert_eq!(redact_sensitive_text(&cleaned), cleaned);
    }
}
