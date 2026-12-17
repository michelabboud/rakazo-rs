//! Secret values a run must never print (TOOL-1 T1-23):
//! TS `redactSecrets`/`redactedRanges` in
//! `packages/core/src/messages/events.ts` over the matcher in
//! `secret-matcher.ts`. Semantics only (no one-pass index):
//! every occurrence of every protected value is found, ranges
//! that overlap merge into one stretch, ranges that only touch
//! stay separate, and each stretch becomes `[redacted]`.

/// What redaction writes in place of a secret.
pub const REDACTED_MARKER: &str = "[redacted]";

/// Shorter lines, or lines with spaces such as a key's BEGIN
/// header, also appear in ordinary text.
const MIN_SECRET_LINE_LENGTH: usize = 16;

/// The values to hide for `secrets`: each non-empty value, and
/// each long unspaced line of a multi-line value such as a
/// private key's body. Duplicates collapse, first-seen order.
pub fn protected_values(secrets: &[String]) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    let mut push = |value: &str| {
        if !value.is_empty() && !values.iter().any(|seen| seen == value) {
            values.push(value.to_owned());
        }
    };
    for secret in secrets {
        push(secret);
        if !secret.contains(['\r', '\n']) {
            continue;
        }
        for line in secret.split(['\r', '\n']) {
            let trimmed = line.trim();
            if trimmed.encode_utf16().count() >= MIN_SECRET_LINE_LENGTH
                && !trimmed.chars().any(char::is_whitespace)
            {
                push(trimmed);
            }
        }
    }
    values
}

/// The stretches protected values cover in `text`, in order,
/// as byte ranges [start, end). Overlapping matches merge;
/// matches that only touch stay separate.
pub fn redacted_ranges(text: &str, secrets: &[String]) -> Vec<(usize, usize)> {
    let mut matches: Vec<(usize, usize)> = Vec::new();
    for value in protected_values(secrets) {
        if value.len() > text.len() {
            continue;
        }
        let mut from = 0;
        while from + value.len() <= text.len() {
            match text[from..].find(&value) {
                Some(offset) => {
                    let start = from + offset;
                    matches.push((start, start + value.len()));
                    from = start + text[start..].chars().next().map(char::len_utf8).unwrap_or(1);
                }
                None => break,
            }
        }
    }
    matches.sort_unstable();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (start, end) in matches {
        match ranges.last_mut() {
            Some(last) if start < last.1 => {
                last.0 = last.0.min(start);
                last.1 = last.1.max(end);
            }
            _ => ranges.push((start, end)),
        }
    }
    ranges
}

/// `text` with every protected stretch replaced by
/// [`REDACTED_MARKER`].
pub fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let ranges = redacted_ranges(text, secrets);
    if ranges.is_empty() {
        return text.to_owned();
    }
    let mut output = String::with_capacity(text.len());
    let mut offset = 0;
    for (start, end) in ranges {
        output.push_str(&text[offset..start]);
        output.push_str(REDACTED_MARKER);
        offset = end;
    }
    output.push_str(&text[offset..]);
    output
}

/// The secret values one run has gathered: values are added
/// as tools learn them, and redaction always uses the whole
/// list (TOOL-1 `RunSecrets`).
#[derive(Clone, Debug, Default)]
pub struct SecretValues {
    values: Vec<String>,
}

impl SecretValues {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add values, keeping first-seen order; empties dropped.
    pub fn add(&mut self, values: impl IntoIterator<Item = String>) {
        for value in values {
            if !value.is_empty() && !self.values.contains(&value) {
                self.values.push(value);
            }
        }
    }

    pub fn list(&self) -> &[String] {
        &self.values
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Whether any protected value occurs in `text`.
    pub fn contains(&self, text: &str) -> bool {
        !redacted_ranges(text, &self.values).is_empty()
    }

    pub fn redact(&self, text: &str) -> String {
        redact_secrets(text, &self.values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn single_value_redacts_every_occurrence() {
        let secrets = owned(&["hunter2"]);
        assert_eq!(
            redact_secrets("pw is hunter2, really hunter2!", &secrets),
            "pw is [redacted], really [redacted]!"
        );
    }

    #[test]
    fn empty_list_leaves_text_unchanged() {
        assert_eq!(redact_secrets("hunter2", &[]), "hunter2");
        assert!(redacted_ranges("hunter2", &[]).is_empty());
    }

    #[test]
    fn overlapping_matches_merge_into_one_stretch() {
        // `abcd` and `cdef` overlap inside `abcdef`.
        let secrets = owned(&["abcd", "cdef"]);
        assert_eq!(redact_secrets("xabcdefy", &secrets), "x[redacted]y");
        assert_eq!(redacted_ranges("xabcdefy", &secrets), vec![(1, 7)]);
    }

    #[test]
    fn touching_matches_stay_two_stretches() {
        let secrets = owned(&["ab", "cd"]);
        assert_eq!(
            redact_secrets("abcd", &secrets),
            "[redacted][redacted]"
        );
        assert_eq!(redacted_ranges("abcd", &secrets), vec![(0, 2), (2, 4)]);
    }

    #[test]
    fn self_overlapping_value_finds_both() {
        let secrets = owned(&["ana"]);
        // Occurrences at 1 and 3 overlap, merging to one stretch.
        assert_eq!(redacted_ranges("banana", &secrets), vec![(1, 6)]);
    }

    #[test]
    fn multiline_value_hides_its_long_lines() {
        let body = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"; // 36 unspaced chars
        let secret = format!("-----BEGIN KEY-----\n{body}\n-----END KEY-----");
        let secrets = vec![secret];
        assert_eq!(
            redact_secrets(&format!("leaked: {body} done"), &secrets),
            "leaked: [redacted] done"
        );
    }

    #[test]
    fn multiline_short_or_spaced_lines_are_not_protected() {
        let secret = "line one\nshort\ntiny".to_owned();
        let secrets = vec![secret];
        // Only the whole value is protected, not its short lines.
        assert_eq!(redact_secrets("short", &secrets), "short");
        assert_eq!(redact_secrets("line one", &secrets), "line one");
    }

    #[test]
    fn spaced_line_of_a_multiline_value_is_not_protected() {
        let secret = "header words go here and there\nABCDEFGHIJKLMNOPQRSTUVWXYZ".to_owned();
        let secrets = vec![secret];
        assert_eq!(
            redact_secrets("header words go here and there", &secrets),
            "header words go here and there"
        );
    }

    #[test]
    fn secret_values_accumulate_and_deduplicate() {
        let mut values = SecretValues::new();
        values.add(owned(&["one", "", "two"]));
        values.add(owned(&["one", "three"]));
        assert_eq!(values.list(), owned(&["one", "two", "three"]).as_slice());
        assert!(values.contains("say three"));
        assert_eq!(values.redact("one two three"), "[redacted] [redacted] [redacted]");
    }

    #[test]
    fn no_case_folding() {
        let secrets = owned(&["Secret"]);
        assert_eq!(redact_secrets("secret SECRET", &secrets), "secret SECRET");
    }
}
