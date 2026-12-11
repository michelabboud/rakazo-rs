//! TS sources:
//! - ~/projects/rakazo/infra/updater/src/updater-logic.ts
//!   (`readEnvAssignment`, `missingSecretAssignments`, `readTagState`,
//!   `truncateOutput`)
//! - ~/projects/rakazo/packages/core/src/deployment/compose-update.ts
//!   (`upsertEnvAssignments`)
//!
//! Compose-style `.env` reading/writing. Reading is line-based: later
//! assignments win, comments and blank lines are ignored, one layer of
//! quoting is removed but escape sequences inside quotes are preserved
//! verbatim. Writing rewrites only managed assignments (including swallowing
//! multi-line quoted values so apparent keys inside them are never treated
//! as assignments), appends missing ones, and preserves the line-ending
//! style of the file.

use std::collections::BTreeMap;

use crate::compose::{
    DEFAULT_IMAGE_TAG, IMAGE_TAG_ENV, PREVIOUS_IMAGE_TAG_ENV, is_valid_image_tag,
};

pub const MAX_STEP_OUTPUT: usize = 8_000;

/// Random hex string of `n` bytes from `/dev/urandom`, falling back to a
/// time-and-pid-seeded scramble when the device is unavailable.
pub fn random_hex(bytes: usize) -> String {
    use std::io::Read;
    let mut buf = vec![0u8; bytes];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut buf))
        .is_ok();
    if !filled {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0)
            ^ (std::process::id() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut state = seed | 1;
        for byte in buf.iter_mut() {
            // xorshift64*
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            *byte = state.wrapping_mul(0x2545_f491_4f6c_dd1d) as u8;
        }
    }
    buf.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Reads one assignment: later wins, `export KEY=value` accepted, one layer
/// of quoting removed (escapes kept verbatim), `#` comments stripped only
/// when preceded by whitespace outside quotes.
pub fn read_env_assignment(contents: &str, key: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for raw in contents.split('\n') {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(separator) = line.find('=') else {
            continue;
        };
        if separator == 0 {
            continue;
        }
        let assigned = strip_export(line[..separator].trim());
        if assigned != key {
            continue;
        }
        let value = &line[separator + 1..];
        found = Some(parse_value(value));
    }
    found
}

fn strip_export(key: &str) -> &str {
    if let Some(rest) = key.strip_prefix("export") {
        let rest = rest.trim_start();
        if !rest.is_empty() && rest.len() < key.len() {
            return rest;
        }
    }
    key
}

fn parse_value(value: &str) -> String {
    let trimmed = value.trim();
    for quote in ['"', '\''] {
        if let Some(content) = quoted_content(trimmed, quote) {
            return content;
        }
    }
    strip_comment(value).trim().to_string()
}

/// If `value` is exactly `<quote>...<quote>` plus optional whitespace and an
/// optional trailing comment, returns the raw inner content (escapes kept).
fn quoted_content(value: &str, quote: char) -> Option<String> {
    let mut chars = value.chars();
    if chars.next() != Some(quote) {
        return None;
    }
    let mut escaped = false;
    let mut end = None;
    for (index, ch) in value.char_indices().skip(1) {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == quote {
            end = Some(index);
            break;
        }
    }
    let end = end?;
    let content = value[1..end].to_string();
    let rest = &value[end + quote.len_utf8()..];
    let rest = rest.trim_start();
    if rest.is_empty() || rest.starts_with('#') {
        Some(content)
    } else {
        None
    }
}

fn strip_comment(value: &str) -> &str {
    // Mirrors /\s+#.*$/: the whitespace before `#` is part of the match, so a
    // `#` glued to the value (e.g. `abc#def`) is data, not a comment.
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'#' && index > 0 && matches!(bytes[index - 1], b' ' | b'\t') {
            return &value[..index];
        }
        index += 1;
    }
    value
}

/// Secrets a newer Compose file requires that an older `.env` never had. A
/// value already present (even set-but-empty quoting counts as present only
/// when non-empty) is never replaced.
pub fn missing_secret_assignments(
    env_contents: &str,
    generate: &dyn Fn() -> String,
) -> BTreeMap<String, String> {
    let mut missing = BTreeMap::new();
    match read_env_assignment(env_contents, "POSTGRES_APP_PASSWORD") {
        None => {
            missing.insert("POSTGRES_APP_PASSWORD".to_string(), generate());
        }
        Some(value) if value.is_empty() => {
            missing.insert("POSTGRES_APP_PASSWORD".to_string(), generate());
        }
        Some(_) => {}
    }
    missing
}

pub fn missing_secret_assignments_random(env_contents: &str) -> BTreeMap<String, String> {
    missing_secret_assignments(env_contents, &|| random_hex(16))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagState {
    pub current_tag: String,
    pub previous_tag: Option<String>,
}

/// What the deployment is pinned to now, ignoring anything in the file that
/// is not a usable tag.
pub fn read_tag_state(env_contents: &str) -> TagState {
    let current = read_env_assignment(env_contents, IMAGE_TAG_ENV);
    let previous = read_env_assignment(env_contents, PREVIOUS_IMAGE_TAG_ENV);
    TagState {
        current_tag: match current {
            Some(tag) if is_valid_image_tag(&tag) => tag,
            _ => DEFAULT_IMAGE_TAG.to_string(),
        },
        previous_tag: match previous {
            Some(tag) if is_valid_image_tag(&tag) => Some(tag),
            _ => None,
        },
    }
}

/// Truncates step output to the last [`MAX_STEP_OUTPUT`] characters.
pub fn truncate_output(value: &str) -> String {
    let text = value.trim_end();
    let count = text.chars().count();
    if count <= MAX_STEP_OUTPUT {
        return text.to_string();
    }
    let skip = count - MAX_STEP_OUTPUT;
    let tail: String = text.chars().skip(skip).collect();
    format!("\u{2026}{tail}")
}

fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_uppercase())
        && chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
}

fn is_valid_env_value(value: &str) -> bool {
    value.len() <= 256
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "._:/@+-".contains(ch))
}

/// Rewrites managed assignments without disturbing anything else. Mirrors the
/// TS regex replacement: whole assignments match (quoted multi-line values
/// are swallowed as one), `export` prefixes and `key: value` YAML-ish lines
/// are recognised, and every occurrence of a managed key is rewritten.
pub fn upsert_env_assignments(
    contents: &str,
    assignments: &BTreeMap<String, String>,
) -> Result<String, String> {
    for (key, value) in assignments {
        if !is_valid_env_key(key) {
            return Err(format!("Refusing to write the env key {key}."));
        }
        if !is_valid_env_value(value) {
            return Err(format!("Refusing to write the value of {key}."));
        }
    }
    let newline = if contents.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut pending: Vec<(String, String)> = assignments
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let lines: Vec<&str> = contents.split('\n').collect();
    let mut next: Vec<String> = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let raw = lines[index].strip_suffix('\r').unwrap_or(lines[index]);
        let (key, logical, consumed) = scan_assignment(&lines, index, raw);
        match key {
            Some(key) if assignments.contains_key(&key) => {
                let bom = if index == 0 { "\u{feff}" } else { "" };
                // The TS replacement re-emits the BOM captured at line start.
                let prefix = if raw.starts_with('\u{feff}') { bom } else { "" };
                next.push(format!("{prefix}{key}={}", assignments[&key]));
                pending.retain(|(pending_key, _)| pending_key != &key);
                index += consumed;
            }
            _ => {
                next.push(logical);
                index += consumed;
            }
        }
    }
    if !pending.is_empty() {
        while next.last().map(String::is_empty) == Some(true) {
            next.pop();
        }
        if !next.is_empty() {
            next.push(String::new());
        }
        for (key, value) in pending {
            next.push(format!("{key}={value}"));
        }
    }
    let rendered = next.join(newline);
    Ok(if rendered.ends_with(newline) {
        rendered
    } else {
        format!("{rendered}{newline}")
    })
}

/// Scans one logical assignment starting at `lines[index]`. Returns the
/// parsed key when the line is an assignment, the (possibly multi-line)
/// logical text, and how many physical lines it spans. Multi-line quoted
/// values are consumed whole so apparent keys inside them stay hidden.
fn scan_assignment(lines: &[&str], index: usize, first: &str) -> (Option<String>, String, usize) {
    let text = first.strip_prefix('\u{feff}').unwrap_or(first);
    let mut rest = text.trim_start_matches([' ', '\t']);
    if let Some(after_export) = rest.strip_prefix("export")
        && after_export.starts_with([' ', '\t'])
    {
        rest = after_export.trim_start_matches([' ', '\t']);
    }
    let key_end = rest
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '-'))
        .unwrap_or(rest.len());
    let key = &rest[..key_end];
    if key.is_empty() {
        return (None, first.to_string(), 1);
    }
    let mut tail = rest[key_end..].trim_start_matches([' ', '\t']);
    let is_assignment = if let Some(after_eq) = tail.strip_prefix('=') {
        tail = after_eq.trim_start_matches([' ', '\t']);
        true
    } else if let Some(after_colon) = tail.strip_prefix(':') {
        // The TS pattern requires at least one blank after `:`.
        if after_colon.starts_with([' ', '\t']) {
            tail = after_colon.trim_start_matches([' ', '\t']);
            true
        } else {
            false
        }
    } else {
        false
    };
    if !is_assignment {
        return (None, first.to_string(), 1);
    }
    // Swallow continuation lines while a quoted value stays open.
    let quote = tail
        .chars()
        .next()
        .filter(|ch| matches!(ch, '\'' | '"' | '`'));
    if let Some(quote) = quote
        && !quote_closed(tail, quote)
    {
        let mut logical = first.to_string();
        let mut consumed = 1;
        while index + consumed < lines.len() {
            let continuation = lines[index + consumed]
                .strip_suffix('\r')
                .unwrap_or(lines[index + consumed]);
            logical.push('\n');
            logical.push_str(continuation);
            consumed += 1;
            if continuation_contains_close(continuation, quote) {
                break;
            }
        }
        return (Some(key.to_string()), logical, consumed);
    }
    (Some(key.to_string()), first.to_string(), 1)
}

fn quote_closed(value: &str, quote: char) -> bool {
    let mut escaped = false;
    for ch in value.chars().skip(1) {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return true;
        }
    }
    false
}

fn continuation_contains_close(line: &str, quote: char) -> bool {
    // A close quote anywhere on the continuation ends the quoted span for
    // the purposes of line consumption; the TS regex then takes the rest of
    // that physical line as tail.
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assignments(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn reads_assignments_like_compose() {
        let contents = "\
# comment\n\
\n\
KEY=first\n\
export KEY=second\n\
QUOTED=\"va # lue\"\n\
SINGLE='it # works'\n\
EMPTY= # just a comment\n\
GLUED=abc#def\n\
SPACED=  value  \n\
";
        assert_eq!(read_env_assignment(contents, "KEY"), Some("second".into()));
        assert_eq!(
            read_env_assignment(contents, "QUOTED"),
            Some("va # lue".into())
        );
        assert_eq!(
            read_env_assignment(contents, "SINGLE"),
            Some("it # works".into())
        );
        assert_eq!(read_env_assignment(contents, "EMPTY"), Some(String::new()));
        assert_eq!(
            read_env_assignment(contents, "GLUED"),
            Some("abc#def".into())
        );
        assert_eq!(
            read_env_assignment(contents, "SPACED"),
            Some("value".into())
        );
        assert_eq!(read_env_assignment(contents, "MISSING"), None);
    }

    #[test]
    fn tag_state_falls_back_for_unusable_tags() {
        let state = read_tag_state("RAKAZO_IMAGE_TAG=v1.2.3\nRAKAZO_IMAGE_TAG_PREVIOUS=sha-abc\n");
        assert_eq!(state.current_tag, "v1.2.3");
        assert_eq!(state.previous_tag.as_deref(), Some("sha-abc"));

        let state = read_tag_state("RAKAZO_IMAGE_TAG=-bad\nRAKAZO_IMAGE_TAG_PREVIOUS=\n");
        assert_eq!(state.current_tag, DEFAULT_IMAGE_TAG);
        assert_eq!(state.previous_tag, None);

        let state = read_tag_state("");
        assert_eq!(state.current_tag, DEFAULT_IMAGE_TAG);
    }

    #[test]
    fn upserts_existing_and_appends_missing() {
        let contents = "FAKE_SETTING=kept\nRAKAZO_IMAGE_TAG=v1.0.0\n";
        let out = upsert_env_assignments(
            contents,
            &assignments(&[
                ("RAKAZO_IMAGE_TAG", "sha-abc123"),
                ("RAKAZO_IMAGE_TAG_PREVIOUS", "v1.0.0"),
            ]),
        )
        .unwrap();
        // Appended assignments are separated by a blank line (TS behavior).
        assert_eq!(
            out,
            "FAKE_SETTING=kept\nRAKAZO_IMAGE_TAG=sha-abc123\n\nRAKAZO_IMAGE_TAG_PREVIOUS=v1.0.0\n"
        );
    }

    #[test]
    fn upsert_preserves_crlf_and_export_shape() {
        let contents = "export RAKAZO_IMAGE_TAG=v1.0.0\r\nOTHER=1\r\n";
        let out = upsert_env_assignments(contents, &assignments(&[("RAKAZO_IMAGE_TAG", "v2.0.0")]))
            .unwrap();
        assert_eq!(out, "RAKAZO_IMAGE_TAG=v2.0.0\r\nOTHER=1\r\n");
    }

    #[test]
    fn upsert_hides_keys_inside_multiline_quotes() {
        let contents = " BLOB=\"line1\nRAKAZO_IMAGE_TAG=inside\nline3\"\nRAKAZO_IMAGE_TAG=v1.0.0\n";
        let out = upsert_env_assignments(contents, &assignments(&[("RAKAZO_IMAGE_TAG", "v9.9.9")]))
            .unwrap();
        assert!(out.contains("RAKAZO_IMAGE_TAG=inside"), "{out}");
        assert!(out.ends_with("RAKAZO_IMAGE_TAG=v9.9.9\n"), "{out}");
    }

    #[test]
    fn upsert_rejects_unsafe_keys_and_values() {
        assert!(upsert_env_assignments("A=1\n", &assignments(&[("lower", "x")])).is_err());
        assert!(upsert_env_assignments("A=1\n", &assignments(&[("KEY", "has space")])).is_err());
        assert!(upsert_env_assignments("A=1\n", &assignments(&[("KEY", "has\nnewline")])).is_err());
    }

    #[test]
    fn missing_secret_only_when_absent_or_empty() {
        let generated = || "generated-password".to_string();
        let missing = missing_secret_assignments("OTHER=1\n", &generated);
        assert_eq!(
            missing.get("POSTGRES_APP_PASSWORD").map(String::as_str),
            Some("generated-password")
        );
        let missing = missing_secret_assignments("POSTGRES_APP_PASSWORD=\n", &generated);
        assert!(missing.contains_key("POSTGRES_APP_PASSWORD"));
        let missing = missing_secret_assignments("POSTGRES_APP_PASSWORD=kept\n", &generated);
        assert!(missing.is_empty());
        assert_eq!(random_hex(16).len(), 32);
    }

    #[test]
    fn truncate_keeps_the_tail() {
        assert_eq!(truncate_output("short  \n"), "short");
        let long = "x".repeat(9_000);
        let truncated = truncate_output(&long);
        assert!(truncated.starts_with('\u{2026}'));
        assert_eq!(truncated.chars().count(), MAX_STEP_OUTPUT + 1);
    }
}
