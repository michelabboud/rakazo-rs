//! TS source: ~/projects/rakazo/packages/contracts/src/threads/search.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.

use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

/// The longest space search query the server accepts, in UTF-16 units.
pub const SEARCH_QUERY_MAX_LENGTH: usize = 200;

/// TS `SearchHitKindSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchHitKind {
    Conversation,
    Message,
    File,
    Link,
    Routine,
}

/// validator schema fn: exactly one of botId or groupId (TS `SearchHitSchema`).
pub fn validate_search_hit_schema(hit: &SearchHit) -> Result<(), ValidationError> {
    if hit.bot_id.is_some() == hit.group_id.is_some() {
        Err(ValidationError::new(
            "Provide exactly one of botId or groupId",
        ))
    } else {
        Ok(())
    }
}

/// TS `SearchHitSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_search_hit_schema"))]
pub struct SearchHit {
    pub kind: SearchHitKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    pub title: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// TS `SearchQueryOutputSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct SearchQueryOutput {
    #[validate(length(max = 25))]
    pub hits: Vec<SearchHit>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use validator::Validate;

    #[test]
    fn search_hit_exactly_one_owner() {
        let mut hit = SearchHit {
            kind: SearchHitKind::Message,
            bot_id: Some("b1".into()),
            bot_name: None,
            group_id: None,
            group_name: None,
            title: "t".into(),
            snippet: "s".into(),
            message_id: None,
            seq: None,
            artifact_id: None,
            routine_id: None,
            url: None,
        };
        assert!(hit.validate().is_ok());
        hit.group_id = Some("g1".into());
        assert!(hit.validate().is_err());
        hit.bot_id = None;
        hit.group_id = None;
        assert!(hit.validate().is_err());
    }
}
