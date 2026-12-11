//! TS source: ~/projects/rakazo/packages/contracts/src/bots/bot-memory.ts
//! TS source: ~/projects/rakazo/packages/contracts/src/bots/scratchpad.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.

use crate::bots::ConversationMode;
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

/// TS `MemoryScopeSchema` in bot-memory.ts (a bot's memory scope setting).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScopeSchema {
    Isolated,
    Shared,
}

/// TS `MemoryScope` in ids.ts (a memory document's owning scope).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Bot,
    User,
    Member,
}

/// The heading seeded when a bot is created.
pub fn initial_bot_memory(name: &str) -> String {
    format!("# {name}\n\n")
}

/// TS `isEmptyBotMemory` on the document's path and content.
pub fn is_empty_bot_memory(path: &str, content: &str) -> bool {
    if content.trim().is_empty() {
        return true;
    }
    if path != MEMORY_INDEX_PATH {
        return false;
    }
    let heading = content.split('\n').next().unwrap_or("");
    heading.starts_with("# ") && content == initial_bot_memory(&heading[2..])
}

/// TS `MemoryDocumentSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryDocument {
    pub id: String,
    pub scope: MemoryScope,
    pub bot_id: Option<String>,
    pub path: String,
    pub content: String,
    pub revision: i64,
    pub updated_at: String,
}

/// TS `MemoryPromptDocumentUseSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryPromptDocumentUse {
    pub scope: MemoryScope,
    pub path: String,
    pub revision: i64,
    pub total_bytes: i64,
    pub included_bytes: i64,
    pub truncated: bool,
}

/// TS `MemoryPromptBudgetSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryPromptBudget {
    pub limit_bytes: i64,
    pub used_bytes: i64,
    pub documents: Vec<MemoryPromptDocumentUse>,
    pub omitted: Vec<MemoryPromptDocumentUse>,
}

/// TS `omittedMemoryKilobytes`.
pub fn omitted_memory_kilobytes(budget: &MemoryPromptBudget) -> i64 {
    let bytes: i64 = budget.omitted.iter().map(|e| e.total_bytes).sum::<i64>()
        + budget
            .documents
            .iter()
            .map(|e| e.total_bytes - e.included_bytes)
            .sum::<i64>();
    bytes.div_euclid(1024) + i64::from(bytes % 1024 != 0)
}

/// Every bot and Space keeps its MEMORY.md index; other documents can be deleted.
pub const MEMORY_INDEX_PATH: &str = "MEMORY.md";
/// Where memory entries go once their end date passes.
pub const MEMORY_ARCHIVE_PATH: &str = "ARCHIVE.md";

pub fn is_deletable_memory_document(path: &str) -> bool {
    path != MEMORY_INDEX_PATH
}

/// The longest team learning a bot may suggest or a reviewer may approve.
pub const MEMORY_SUGGESTION_MAX_LENGTH: usize = 1_000;

/// TS `MemorySuggestionSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySuggestion {
    pub id: String,
    pub bot_id: String,
    pub content: String,
    /// The actor's own suggestion, which they see until it is reviewed.
    pub mine: bool,
    pub created_at: String,
}

/// TS `MemorySuggestionListSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySuggestionList {
    /// The bot's creator or a Space owner, who approve or reject suggestions.
    pub can_review: bool,
    pub suggestions: Vec<MemorySuggestion>,
}

/// TS `ReviewMemorySuggestionInput` decision enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewMemoryDecision {
    Approve,
    Reject,
}

/// TS `ReviewMemorySuggestionInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ReviewMemorySuggestionInput {
    pub suggestion_id: String,
    pub decision: ReviewMemoryDecision,
    /// The reviewer's edit, approved in place of what the bot wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 1000))]
    pub content: Option<String>,
}

/// TS `ScratchpadItemStatusSchema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum ScratchpadItemStatus {
    #[default]
    Open,
    Parked,
    Done,
}


/// TS `ScratchpadItemSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScratchpadItem {
    pub id: String,
    pub bot_id: String,
    pub title: String,
    pub status: ScratchpadItemStatus,
    pub notes: String,
    pub created_at: String,
    pub updated_at: String,
}

/// TS `ScratchpadItemTitle` max length (trimmed, min 1).
pub const SCRATCHPAD_ITEM_TITLE_MAX_LENGTH: usize = 200;

/// Validates a scratchpad title like TS `ScratchpadItemTitle` (after trim).
pub fn validate_scratchpad_title(title: &str) -> Result<(), ValidationError> {
    let trimmed = title.trim();
    if !trimmed.is_empty() && trimmed.chars().count() <= SCRATCHPAD_ITEM_TITLE_MAX_LENGTH {
        Ok(())
    } else {
        Err(ValidationError::new("scratchpad_title_length"))
    }
}

/// TS `CreateScratchpadItemInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct CreateScratchpadItemInput {
    pub bot_id: String,
    #[validate(custom(function = "validate_scratchpad_title"))]
    pub title: String,
    #[serde(default)]
    pub status: ScratchpadItemStatus,
    #[serde(default)]
    #[validate(length(max = 4000))]
    pub notes: String,
    /// The mode the member drafted under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_mode: Option<ConversationMode>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_helpers_and_scratchpad_title() {
        assert_eq!(initial_bot_memory("Chief"), "# Chief\n\n");
        assert!(is_empty_bot_memory(MEMORY_INDEX_PATH, "# Old Name\n\n"));
        assert!(!is_empty_bot_memory(MEMORY_INDEX_PATH, "# X\n\nlearned"));
        assert!(is_deletable_memory_document("notes.md"));
        assert!(validate_scratchpad_title("  ok  ").is_ok());
        assert!(validate_scratchpad_title("   ").is_err());
        assert!(validate_scratchpad_title(&"a".repeat(201)).is_err());
    }
}
