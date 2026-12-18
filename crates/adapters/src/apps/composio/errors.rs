//! Composio error shapes, classification, and credential
//! redaction (TS `composio-errors.ts`). Every message that
//! leaves this module is cleaned with the same rules (E4).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// One failed provider call (TS SDK `ComposioError`): the
/// HTTP status when an answer came back, the message, and
/// the provider's detail object when it sent one.
#[derive(Clone, Debug)]
pub struct ApiError {
    pub status: Option<u16>,
    pub message: String,
    pub details: Option<Value>,
}

impl ApiError {
    pub fn new(status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            details: None,
        }
    }

    pub fn is_not_found(&self) -> bool {
        self.status == Some(404)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

/// E1: no answer (time-out, connection, cancelled), 408,
/// 429, or 5xx.
pub fn is_outage(error: &ApiError) -> bool {
    match error.status {
        None => true,
        Some(status) => status == 408 || status == 429 || status >= 500,
    }
}

/// E2: 400 with the stale connected-account slug.
pub fn is_stale_account(error: &ApiError) -> bool {
    error.status == Some(400)
        && error
            .details
            .as_ref()
            .and_then(|details| details.get("slug"))
            .and_then(Value::as_str)
            == Some("ToolRouterV2_InvalidConnectedAccountIds")
}

/// The `ca_…` ids a stale-account refusal names (E2).
pub fn stale_account_ids(error: &ApiError) -> HashSet<String> {
    let mut ids = HashSet::new();
    let message = error
        .details
        .as_ref()
        .and_then(|details| details.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let bytes = message.as_bytes();
    let mut i = 0;
    while i + 3 <= bytes.len() {
        if &bytes[i..i + 3] == b"ca_"
            && (i == 0 || !is_word_byte(bytes[i - 1]))
        {
            let mut end = i + 3;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            if end > i + 3 {
                ids.insert(message[i..end].to_string());
            }
            i = end;
        } else {
            i += 1;
        }
    }
    ids
}

/// E3: the toolkit needs no sign-in.
pub fn is_no_auth_toolkit(error: &ApiError) -> bool {
    error.message.contains("ToolkitsIsNoAuth")
        || error.message.contains("does not require authentication")
}

/// E3: the provider has no usable sign-in for the toolkit.
pub fn is_no_managed_auth(error: &ApiError) -> bool {
    error.message.contains("ToolRouterV2_NoManagedAuth")
}

/// The `logId` values a result carries, in first-seen order.
pub fn collect_log_ids(value: &Value) -> Vec<String> {
    fn walk(node: &Value, ids: &mut Vec<String>, seen: &mut HashSet<String>) {
        match node {
            Value::Array(items) => {
                for item in items {
                    walk(item, ids, seen);
                }
            }
            Value::Object(map) => {
                for (key, nested) in map {
                    if (key == "logId" || key == "log_id")
                        && let Some(id) = nested.as_str()
                        && !id.is_empty()
                        && seen.insert(id.to_string())
                    {
                        ids.push(id.to_string());
                    } else {
                        walk(nested, ids, seen);
                    }
                }
            }
            _ => {}
        }
    }
    let mut ids = Vec::new();
    walk(value, &mut ids, &mut HashSet::new());
    ids
}

/// `COMPOSIO_MULTI_EXECUTE_TOOL` failures name each tool's
/// real error in `data.results`; keep those (CON-21 reads).
pub fn result_error(summary: &str, data: &Value) -> String {
    let Some(results) = data.get("results").and_then(Value::as_array) else {
        return summary.to_string();
    };
    let mut details: Vec<String> = Vec::new();
    for entry in results {
        let error_text = entry
            .get("error")
            .and_then(nonempty_str)
            .or_else(|| entry.pointer("/response/error").and_then(nonempty_str));
        let Some(error_text) = error_text else {
            continue;
        };
        let redacted = redact_text(error_text);
        let detail = if redacted.chars().count() > 500 {
            let cut: String = redacted.chars().take(500).collect();
            format!("{cut}…")
        } else {
            redacted
        };
        details.push(match entry.get("tool_slug").and_then(Value::as_str) {
            Some(slug) => format!("{slug}: {detail}"),
            None => detail,
        });
    }
    if details.is_empty() {
        return summary.to_string();
    }
    let shown = &details[..details.len().min(5)];
    let more = details.len() - shown.len();
    let mut text = format!("{summary}: {}", shown.join("; "));
    if more > 0 {
        text.push_str(&format!("; +{more} more"));
    }
    text
}

fn nonempty_str(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

/// The recovery sentence for an access refusal, when the
/// provider's text names the cause (CON-21's hint).
pub fn with_recovery_hint(message: &str) -> String {
    let hinted = with_shared_access_hint(message);
    if hinted != message {
        return hinted;
    }
    let Some((_reason, recovery)) = access_refusal(message, None) else {
        return message.to_string();
    };
    format!("{}. {recovery}", trim_sentence_end(&hinted))
}

/// A connection made without the delegated shared scope is
/// refused for any mailbox or calendar but the user's own.
pub fn with_shared_access_hint(message: &str) -> String {
    let Some(scope) = shared_access_scope(message) else {
        return message.to_string();
    };
    format!(
        "{}. This call needs the {scope} permission; reconnect if the connection was made before it was added.",
        trim_sentence_end(message)
    )
}

fn trim_sentence_end(message: &str) -> &str {
    let mut end = message.len();
    while end > 0 {
        let ch = message[..end].chars().next_back().expect("non-empty prefix");
        if ch == '.' || ch.is_whitespace() {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    &message[..end]
}

fn shared_access_scope(message: &str) -> Option<String> {
    const KINDS: [&str; 4] = ["Mail", "Calendars", "Contacts", "Tasks"];
    const PERMISSIONS: [&str; 5] = ["ReadBasic", "ReadWrite", "Read", "Send", ""];
    let bytes = message.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let boundary = i == 0 || !is_word_byte(bytes[i - 1]);
        if boundary {
            for kind in KINDS {
                if message[i..].starts_with(kind) {
                    let after_kind = i + kind.len();
                    if bytes.get(after_kind) == Some(&b'.') {
                        for permission in PERMISSIONS.iter().filter(|p| !p.is_empty()) {
                            let start = after_kind + 1;
                            if message[start..].starts_with(permission) {
                                let shared = start + permission.len();
                                if message[shared..].starts_with(".Shared") {
                                    let next_at = shared + ".Shared".len();
                                    let blocked = match bytes.get(next_at) {
                                        Some(byte) if is_word_byte(*byte) => true,
                                        Some(b'.') => bytes
                                            .get(next_at + 1)
                                            .is_some_and(|byte| byte.is_ascii_alphanumeric()),
                                        _ => false,
                                    };
                                    if !blocked {
                                        return Some(message[i..next_at].to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// The cause of an access refusal and what fixes it, from
/// the codes the provider put in the text (or the status).
pub fn access_refusal(text: &str, status: Option<u16>) -> Option<(&'static str, &'static str)> {
    const REASONS: [(&str, &str); 4] = [
        ("api_disabled", "This API is turned off in the Google Cloud project the connection uses; turn it on there. Reconnecting will not help."),
        ("missing_permission", "The connection was not granted this permission; reconnect and allow the requested access."),
        ("rate_limited", "The provider is limiting requests; try again in a few minutes. Reconnecting will not help."),
        ("signed_out", "The account's sign-in expired or was revoked; reconnect it. If a Google connection keeps expiring about a week after connecting, its OAuth app is in testing mode and must be published."),
    ];
    let reason = if contains_token(text, "accessNotConfigured")
        || contains_token(text, "SERVICE_DISABLED")
        || contains_phrase(text, "has not been used in project", false)
    {
        Some("api_disabled")
    } else if contains_token(text, "insufficientPermissions")
        || contains_token(text, "ACCESS_TOKEN_SCOPE_INSUFFICIENT")
        || contains_phrase(text, "insufficient authentication scopes", true)
    {
        Some("missing_permission")
    } else if contains_token(text, "rateLimitExceeded")
        || contains_token(text, "userRateLimitExceeded")
        || contains_token(text, "quotaExceeded")
        || contains_token(text, "dailyLimitExceeded")
        || contains_token(text, "RATE_LIMIT_EXCEEDED")
        || contains_token(text, "ApplicationThrottled")
    {
        Some("rate_limited")
    } else if contains_token(text, "authError")
        || contains_token(text, "invalid_grant")
        || contains_token(text, "UNAUTHENTICATED")
        || contains_token(text, "InvalidAuthenticationToken")
        || contains_phrase(text, "invalid authentication credentials", true)
    {
        Some("signed_out")
    } else {
        match status {
            Some(401) => Some("signed_out"),
            Some(429) => Some("rate_limited"),
            _ => None,
        }
    }?;
    let recovery = REASONS
        .iter()
        .find(|(name, _)| *name == reason)
        .map(|(_, recovery)| *recovery)
        .expect("reason listed");
    Some((reason, recovery))
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// `\bTOKEN\b` (case-sensitive) somewhere in the text.
fn contains_token(text: &str, token: &str) -> bool {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(at) = text[from..].find(token) {
        let start = from + at;
        let end = start + token.len();
        let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_word_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

/// `\bphrase\b` somewhere (optionally case-insensitive);
/// the phrase starts and ends with a word character.
fn contains_phrase(text: &str, phrase: &str, insensitive: bool) -> bool {
    let haystack = if insensitive {
        text.to_lowercase()
    } else {
        text.to_string()
    };
    let needle = if insensitive {
        phrase.to_lowercase()
    } else {
        phrase.to_string()
    };
    contains_token(&haystack, &needle)
}

// ---------------------------------------------------------------------------
// E4 redaction: named credential fields in texts and objects,
// `COMPOSIO_API_KEY …`, `ak_…`, `ck_…`, `sk-or-v1-…`, `Bearer …`.
// ---------------------------------------------------------------------------

/// Credential field names (lowercase), the TS alternation
/// expanded over its optional separators.
fn credential_variants() -> Vec<String> {
    let mut variants = Vec::new();
    let seps = ["_", "-", ""];
    for a in seps {
        for b in seps {
            variants.push(format!("composio{a}api{b}key"));
        }
    }
    for sep in seps {
        variants.push(format!("access{sep}token"));
        variants.push(format!("refresh{sep}token"));
        variants.push(format!("id{sep}token"));
        variants.push(format!("session{sep}token"));
        variants.push(format!("client{sep}secret"));
        variants.push(format!("api{sep}key"));
    }
    variants.push("password".to_string());
    variants.push("passwd".to_string());
    variants.push("secret".to_string());
    variants.sort_by_key(|v| std::cmp::Reverse(v.len()));
    variants
}

fn is_credential_field(key: &str) -> bool {
    let lowered = key.to_lowercase();
    credential_variants().iter().any(|v| v == &lowered)
}

/// Clean one message for a log line or a caller (E4).
pub fn redact_text(value: &str) -> String {
    let assigned = redact_assignments(value);
    let bare = redact_bare_composio_key(&assigned);
    redact_literals(&bare)
}

/// Clean a payload value recursively (E4): credential field
/// values become `[redacted]`; keys the literals redaction
/// makes equal get `~2`, `~3` suffixes.
pub fn redact_value(data: &Value) -> Value {
    match data {
        Value::String(text) => Value::String(redact_text(text)),
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        Value::Object(map) => {
            let mut seen: HashMap<String, u32> = HashMap::new();
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, value) in map {
                let base = redact_literals(key);
                let count = seen.entry(base.clone()).or_insert(0);
                *count += 1;
                let distinct = if *count == 1 {
                    base
                } else {
                    format!("{base}~{}", *count)
                };
                let cleaned = if is_credential_field(key) {
                    Value::String("[redacted]".to_string())
                } else {
                    redact_value(value)
                };
                out.insert(distinct, cleaned);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// `name = value` / `name: value` with a credential field
/// name: the value becomes `"[redacted]"`.
fn redact_assignments(value: &str) -> String {
    let variants = credential_variants();
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some((value_start, value_end)) = match_assignment(value, &variants, i) {
            out.extend_from_slice(&bytes[i..value_start]);
            out.extend_from_slice(b"\"[redacted]\"");
            i = value_end;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// At `start`: optional quote, credential name, optional
/// quote, separators, then the value span.
fn match_assignment(
    text: &str,
    variants: &[String],
    start: usize,
) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut j = start;
    if bytes.get(j) == Some(&b'"') || bytes.get(j) == Some(&b'\'') {
        j += 1;
    }
    let before_ok = j == start && (start == 0 || !is_word_byte(bytes[start - 1]));
    if !before_ok && j == start {
        return None;
    }
    let mut name_end = None;
    for variant in variants {
        let end = j + variant.len();
        if end > bytes.len() {
            continue;
        }
        if text[j..end].eq_ignore_ascii_case(variant)
            && (end == bytes.len() || !is_word_byte(bytes[end]))
        {
            name_end = Some(end);
            break;
        }
    }
    let mut k = name_end?;
    if bytes.get(k) == Some(&b'"') || bytes.get(k) == Some(&b'\'') {
        k += 1;
    }
    while bytes.get(k).is_some_and(|b| b.is_ascii_whitespace()) {
        k += 1;
    }
    if !matches!(bytes.get(k), Some(b'=') | Some(b':')) {
        return None;
    }
    k += 1;
    while bytes.get(k).is_some_and(|b| b.is_ascii_whitespace()) {
        k += 1;
    }
    let value_end = match_value_end(bytes, k);
    Some((k, value_end))
}

/// The span of one assignment value: a quoted string, or an
/// unquoted run that may continue past `;` segments that do
/// not themselves start an assignment.
fn match_value_end(bytes: &[u8], start: usize) -> usize {
    if let Some(quote) = bytes.get(start).filter(|b| **b == b'"' || **b == b'\'') {
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == *quote {
                return i + 1;
            }
            i += 1;
        }
        // Unterminated: fall through to the unquoted run.
    }
    let mut i = start;
    let run = |bytes: &[u8], mut i: usize| {
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b',' | b'&' | b';' | b'}')
        {
            i += 1;
        }
        i
    };
    i = run(bytes, i);
    while bytes.get(i) == Some(&b';') {
        // `;word=` / `;word:` starts the next pair: stop.
        let mut j = i + 1;
        while bytes.get(j).is_some_and(|b| is_word_byte(*b)) {
            j += 1;
        }
        if j > i + 1 && matches!(bytes.get(j), Some(b'=') | Some(b':')) {
            break;
        }
        i = run(bytes, i + 1);
    }
    i
}

/// `COMPOSIO_API_KEY value` with no `=` or `:` after the
/// name becomes `COMPOSIO_API_KEY=[redacted]`.
fn redact_bare_composio_key(value: &str) -> String {
    const NAME: &str = "COMPOSIO_API_KEY";
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if value[i..].len() >= NAME.len()
            && value[i..i + NAME.len()].eq_ignore_ascii_case(NAME)
        {
            let k = i + NAME.len();
            let mut probe = k;
            while bytes.get(probe).is_some_and(|b| b.is_ascii_whitespace()) {
                probe += 1;
            }
            let has_separator = matches!(bytes.get(probe), Some(b'=') | Some(b':'));
            let mut v = k;
            while bytes.get(v).is_some_and(|b| b.is_ascii_whitespace()) {
                v += 1;
            }
            if !has_separator && v > k && v < bytes.len() {
                let value_end = match_value_end(bytes, v);
                out.extend_from_slice(NAME.as_bytes());
                out.extend_from_slice(b"=[redacted]");
                i = value_end;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `ak_…`, `ck_…`, `sk-or-v1-…`, and `Bearer …` literals.
fn redact_literals(value: &str) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &value[i..];
        let mut replaced: Option<usize> = None;
        for prefix in ["ak_", "ck_", "sk-or-v1-"] {
            if rest.starts_with(prefix) {
                let mut end = i + prefix.len();
                while bytes.get(end).is_some_and(|b| b.is_ascii_alphanumeric()) {
                    end += 1;
                }
                if end > i + prefix.len() {
                    replaced = Some(end);
                }
                break;
            }
        }
        if replaced.is_none() && rest.len() >= 6 && rest[..6].eq_ignore_ascii_case("bearer") {
            let mut k = i + 6;
            let after_name = k;
            while bytes.get(k).is_some_and(|b| b.is_ascii_whitespace()) {
                k += 1;
            }
            let mut end = k;
            while bytes.get(end).is_some_and(|b| !b.is_ascii_whitespace()) {
                end += 1;
            }
            if k > after_name && end > k {
                out.extend_from_slice(b"Bearer [redacted]");
                i = end;
                continue;
            }
        }
        match replaced {
            Some(end) => {
                out.extend_from_slice(b"[redacted]");
                i = end;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_assignments_and_literals() {
        assert_eq!(
            redact_text("api_key=abc123 done"),
            "api_key=\"[redacted]\" done"
        );
        assert_eq!(
            redact_text(&format!("token: Bearer xyz{}", 789)),
            "token: Bearer [redacted]"
        );
        assert_eq!(
            redact_text("COMPOSIO_API_KEY ak_secret99"),
            "COMPOSIO_API_KEY=[redacted]"
        );
        assert_eq!(redact_text("key is ck_live1"), "key is [redacted]");
        assert_eq!(
            redact_text(&format!("{}-or-v1-abc{} end", "sk", 123)),
            "[redacted] end"
        );
        assert_eq!(
            redact_text("\"password\": \"hunter2\""),
            "\"password\": \"[redacted]\""
        );
        assert_eq!(
            redact_text("api_key=one;other=two"),
            "api_key=\"[redacted]\";other=two"
        );
    }

    #[test]
    fn redacts_payload_fields() {
        let value = serde_json::json!({
            "apiKey": "abc",
            "note": "Bearer abc",
            "ak_x1": 1,
            "ak_y2": 2,
            "nested": { "client_secret": "s3", "ok": true }
        });
        let cleaned = redact_value(&value);
        assert_eq!(cleaned["apiKey"], "[redacted]");
        assert_eq!(cleaned["note"], "Bearer [redacted]");
        assert_eq!(cleaned["nested"]["client_secret"], "[redacted]");
        assert_eq!(cleaned["nested"]["ok"], true);
        // Two keys redacting to the same name get ~2.
        let keys: Vec<&str> = cleaned.as_object().unwrap().keys().map(String::as_str).collect();
        assert!(keys.iter().any(|k| k.ends_with("~2")), "{keys:?}");
    }

    #[test]
    fn classifies_errors() {
        let outage = ApiError::new(None, "timed out");
        assert!(is_outage(&outage));
        assert!(is_outage(&ApiError::new(Some(503), "x")));
        assert!(!is_outage(&ApiError::new(Some(400), "x")));
        let stale = ApiError {
            status: Some(400),
            message: "bad".into(),
            details: Some(serde_json::json!({
                "slug": "ToolRouterV2_InvalidConnectedAccountIds",
                "message": "unknown ca_abc1 and ca_def-2_x done"
            })),
        };
        assert!(is_stale_account(&stale));
        let ids = stale_account_ids(&stale);
        assert!(ids.contains("ca_abc1") && ids.contains("ca_def-2_x"), "{ids:?}");
        assert!(is_no_auth_toolkit(&ApiError::new(Some(400), "ToolkitsIsNoAuth")));
        assert!(is_no_managed_auth(&ApiError::new(
            Some(400),
            "ToolRouterV2_NoManagedAuth"
        )));
    }
}
