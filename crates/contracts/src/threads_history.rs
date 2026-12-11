//! TS source: ~/projects/rakazo/packages/contracts/src/threads/history.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.
//! The TS preprocess folding `query` into `queries` is `fold_query_inputs`.

use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

/// Leave room for both query attribution and a complete continuation inside a 10k result.
pub const HISTORY_QUERIES_MAX_BYTES: usize = 3000;
pub const HISTORY_QUERIES_MAX: usize = 5;
pub const HISTORY_SEARCH_COMPACT_PAGE_SIZE: usize = 5;
pub const HISTORY_SEARCH_MAX_RESULTS: usize = 8;
/// Files one history response lists (see TS `HistoryReadInputSchema`).
pub const HISTORY_ATTACHMENTS_PER_RESPONSE: usize = 20;

/// The categories history search can filter by.
pub const HISTORY_SEARCH_KINDS: [&str; 4] =
    ["bot_messages", "user_messages", "bot_replies", "tool_work"];

/// TS `HISTORY_SEARCH_KINDS` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySearchKind {
    BotMessages,
    UserMessages,
    BotReplies,
    ToolWork,
}

/// Whether a value is an ISO date or an offset datetime denoting a whole day boundary.
pub fn is_valid_history_date_boundary(value: &str) -> bool {
    if chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok() {
        return true;
    }
    chrono::DateTime::parse_from_rfc3339(value).is_ok()
}

/// validator custom fn for TS `HistoryDateBoundary`.
pub fn validate_history_date_boundary(value: &str) -> Result<(), ValidationError> {
    if is_valid_history_date_boundary(value) {
        Ok(())
    } else {
        Err(ValidationError::new(
            "Use an ISO date (2026-01-01) or a datetime with Z or an offset (2026-01-01T08:00:00+08:00)",
        ))
    }
}

/// Keeps the first of query variants that differ only in case or surrounding space.
pub fn without_repeated_queries<T: AsRef<str>>(values: &[T]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for value in values {
        let text = value.as_ref();
        let key = text.trim().to_lowercase();
        if seen.insert(key) {
            out.push(text.to_string());
        }
    }
    out
}

/// TS `HistoryQueriesSchema` parse: 1..5 trimmed queries, deduped, JSON <= 3000 bytes.
pub fn parse_history_queries(values: &[String]) -> Result<Vec<String>, ValidationError> {
    if values.is_empty() || values.len() > HISTORY_QUERIES_MAX {
        return Err(ValidationError::new("history_queries_length"));
    }
    for value in values {
        let t = value.trim();
        if t.is_empty() || t.chars().count() > 500 {
            return Err(ValidationError::new("history_query_length"));
        }
    }
    let deduped = without_repeated_queries(values);
    let json = serde_json::to_string(&deduped).unwrap_or_default();
    if json.len() > HISTORY_QUERIES_MAX_BYTES {
        return Err(ValidationError::new("history_queries_too_many_bytes"));
    }
    Ok(deduped)
}

/// validator custom fn wrapping `parse_history_queries` for the queries field.
pub fn validate_history_queries(values: &[String]) -> Result<(), ValidationError> {
    parse_history_queries(values)?;
    Ok(())
}

/// TS `foldQueryInputs` preprocess on a JSON object (query/queries folding).
pub fn fold_query_inputs(input: &serde_json::Value) -> serde_json::Value {
    let Some(obj) = input.as_object() else {
        return input.clone();
    };
    let query = obj.get("query").cloned();
    let queries_raw = obj.get("queries").cloned();
    let mut rest: serde_json::Map<String, serde_json::Value> = obj
        .iter()
        .filter(|(k, _)| *k != "query" && *k != "queries")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let list: Option<serde_json::Value> = match &queries_raw {
        Some(serde_json::Value::String(s)) => Some(serde_json::json!([s])),
        other => other.clone(),
    };
    match (query, list) {
        (None, None) => serde_json::Value::Object(rest),
        (q, None) => {
            if let Some(q) = q {
                rest.insert("query".into(), q);
            }
            serde_json::Value::Object(rest)
        }
        (None, Some(l)) => {
            rest.insert("queries".into(), l);
            serde_json::Value::Object(rest)
        }
        (Some(q), Some(l)) => {
            if !l.is_array() {
                rest.insert("queries".into(), l);
                return serde_json::Value::Object(rest);
            }
            let mut merged: Vec<String> = Vec::new();
            if let Some(qs) = q.as_str() {
                merged.push(qs.to_string());
            }
            for item in l.as_array().unwrap() {
                if let Some(s) = item.as_str() {
                    merged.push(s.to_string());
                }
            }
            let deduped = without_repeated_queries(&merged);
            let capped: Vec<String> = deduped.into_iter().take(HISTORY_QUERIES_MAX).collect();
            rest.insert(
                "queries".into(),
                serde_json::Value::Array(
                    capped.into_iter().map(serde_json::Value::String).collect(),
                ),
            );
            serde_json::Value::Object(rest)
        }
    }
}

/// TS `HistorySearchInputSchema.scope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistorySearchScope {
    #[serde(rename = "this_chat")]
    ThisChat,
    #[serde(rename = "my_chats")]
    MyChats,
}

/// validator schema fn: exactly one of query or queries, or neither with kinds.
pub fn validate_history_search_input_schema(
    input: &HistorySearchInput,
) -> Result<(), ValidationError> {
    let ok = if input.query.is_some() {
        input.queries.is_none()
    } else {
        input.queries.is_some() || input.kinds.is_some()
    };
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new(
            "Provide exactly one of query or queries, or neither with kinds",
        ))
    }
}

/// TS `HistorySearchInputSchema` (after `fold_query_inputs` in TS).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_history_search_input_schema"))]
pub struct HistorySearchInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<HistorySearchScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 4))]
    pub kinds: Option<Vec<HistorySearchKind>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_history_queries"))]
    pub queries: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0, max = 10000))]
    pub offset: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 500))]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_history_date_boundary"))]
    pub before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_history_date_boundary"))]
    pub after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0))]
    pub before_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 1, max = 20))]
    pub limit: Option<i64>,
}

/// TS `HistoryReadInputSchema.direction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryReadDirection {
    Around,
    Older,
    Newer,
}

/// TS `HistoryReadInputSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct HistoryReadInput {
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_after_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_after_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0))]
    pub outcome_after_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0))]
    pub text_offset: Option<i64>,
    /// Continues the anchor message's attachment list from a returned offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 0))]
    pub attachment_offset: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<HistoryReadDirection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(range(min = 1, max = 20))]
    pub limit: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_folding_and_bounds() {
        let folded =
            fold_query_inputs(&serde_json::json!({"query":" Foo ","queries":["foo","bar"]}));
        assert_eq!(folded["queries"], serde_json::json!([" Foo ", "bar"]));
        assert!(folded.get("query").is_none());
        let parsed = parse_history_queries(&["One".into(), "one".into(), " two ".into()]).unwrap();
        assert_eq!(parsed, vec!["One".to_string(), " two ".to_string()]);
        assert!(is_valid_history_date_boundary("2026-01-01"));
        assert!(is_valid_history_date_boundary("2026-01-01T08:00:00+08:00"));
        assert!(!is_valid_history_date_boundary("2026-13-01"));
        assert_eq!(HISTORY_SEARCH_KINDS.len(), 4);
    }
}
