//! TS sources:
//! - `~/projects/rakazo/packages/memory/src/index.ts` (`MarkdownMemoryStore`)
//! - `~/projects/rakazo/packages/adapter-kit/src/memory.ts` (request types,
//!   `MemoryRevisionConflictError`)
//! - `~/projects/rakazo/packages/adapter-kit/src/interfaces.ts`
//!   (`MemoryStore` interface)
//! - `~/projects/rakazo/packages/core/src/node/bot-memory-limit.ts`
//!   (4 KB default bot memory limit)
//!
//! This wave ports the interface and an in-memory implementation
//! ([`InMemoryMemoryStore`], the emulator/test-mode twin of the Prisma
//! store). The Postgres-backed store ([`PostgresMemoryStore`]) mirrors
//! the TS `MarkdownMemoryStore` over sqlx, including the locked-bot
//! assert on manual edits.

/// Identifies the originating TypeScript module for this crate.
pub const TS_SOURCE: &str = "packages/memory/src/index.ts";

mod in_memory;
pub mod postgres;

pub use in_memory::InMemoryMemoryStore;
pub use postgres::PostgresMemoryStore;

use serde::{Deserialize, Serialize};

/// Default bot memory ceiling in bytes: `RAKAZO_BOT_MEMORY_MAX_KB`
/// kilobytes when it is a positive integer, else 4 KB.
/// Mirrors `botMemoryMaxBytes()` in `packages/core/src/node/bot-memory-limit.ts`.
pub const DEFAULT_MAX_BYTES: usize = 4 * 1024;
/// Alias naming the bot-memory limit explicitly.
pub const DEFAULT_BOT_MEMORY_MAX_BYTES: usize = DEFAULT_MAX_BYTES;
/// Environment variable overriding [`DEFAULT_MAX_BYTES`].
pub const BOT_MEMORY_MAX_KB_ENV: &str = "RAKAZO_BOT_MEMORY_MAX_KB";

/// Parse a `RAKAZO_BOT_MEMORY_MAX_KB` value: a positive integer number of
/// kilobytes, else the 4 KB default. `None` and blank mean the default.
pub fn bot_memory_max_bytes_from_env(raw: Option<&str>) -> usize {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty());
    let kilobytes: i64 = match trimmed {
        Some(s) => match s.parse::<i64>() {
            Ok(n) if n >= 1 => n,
            _ => 4,
        },
        None => 4,
    };
    (kilobytes as usize) * 1024
}

/// The configured bot memory ceiling from the process environment.
pub fn bot_memory_max_bytes() -> usize {
    bot_memory_max_bytes_from_env(std::env::var(BOT_MEMORY_MAX_KB_ENV).ok().as_deref())
}

/// Which memory pool a document belongs to (TS `MemoryDocumentScope`).
/// `"member"` is one member's private memory with a bot; it needs `botId`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryDocumentScope {
    Bot,
    User,
    Member,
}

/// Scope filter for search (TS `MemorySearchRequest["scope"]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemorySearchScope {
    Bot,
    User,
    All,
}

/// Scope filter for export (TS `MemoryExportRequest["scope"]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryExportScope {
    Bot,
    User,
    All,
}

/// Caller context (TS `AdapterContext` + `MemoryEditContext.manualEdit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterContext {
    pub operation_id: String,
    pub trace_id: String,
    pub space_id: String,
    pub user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// A person editing shared bot memory through settings, rather than a
    /// run writing its own memory (TS `MemoryEditContext.manualEdit`).
    #[serde(default)]
    pub manual_edit: bool,
}

/// Edit context alias (TS `MemoryEditContext extends AdapterContext`).
pub type MemoryEditContext = AdapterContext;

/// Provider descriptor (TS `AdapterDescriptor<T>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterDescriptor<C> {
    pub id: String,
    pub contract_version: String,
    pub adapter_version: String,
    pub capabilities: C,
}

/// Markdown memory capabilities (TS `MemoryCapabilities`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCapabilities {
    pub search: bool,
    pub revisions: bool,
    #[serde(rename = "markdownPortable")]
    pub markdown_portable: bool,
}

/// A portable file exchanged by markdown export/import
/// (TS `PortableFile` in adapter-kit `computers.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableFile {
    pub path: String,
    pub content: Vec<u8>,
}

/// Read request (TS `MemoryReadRequest`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryReadRequest {
    pub scope: MemoryDocumentScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    /// For `"member"`: whose memory. Defaults to the context's user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// One stored document in a snapshot (TS `MemorySnapshot["documents"][number]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryDocument {
    pub id: String,
    pub path: String,
    pub content: String,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// Read result (TS `MemorySnapshot`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MemorySnapshot {
    pub documents: Vec<MemoryDocument>,
}

/// Search request (TS `MemorySearchRequest`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySearchRequest {
    pub query: String,
    pub scope: MemorySearchScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
}

/// One search hit (TS `MemorySearchResult`); `score` is always 1 for the
/// substring search in the Markdown store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemorySearchResult {
    pub path: String,
    pub snippet: String,
    pub score: f64,
}

/// Commit (full-document save) request (TS `MemoryCommitRequest`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCommitRequest {
    pub scope: MemoryDocumentScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_user_id: Option<String>,
    pub path: String,
    pub content: String,
    /// When set, commit fails if the live document revision is no longer
    /// this value (a missing document counts as revision 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_thread_id: Option<String>,
}

/// Remove request (TS `MemoryRemoveRequest`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRemoveRequest {
    /// When set, only this exact document is removed, never a newer one at
    /// the same path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub scope: MemoryDocumentScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_user_id: Option<String>,
    pub path: String,
}

/// The committed revision (TS `MemoryRevision`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRevision {
    pub id: String,
    pub path: String,
    pub revision: i64,
    pub content: String,
}

/// Export request (TS `MemoryExportRequest`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryExportRequest {
    pub scope: MemoryExportScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
}

/// One recorded revision (TS `memoryRevision` / `memberMemoryRevision` rows).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRevisionRecord {
    pub document_id: String,
    pub revision: i64,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_thread_id: Option<String>,
}

/// Exact conflict message (TS `MEMORY_REVISION_CONFLICT_ERROR`).
pub const MEMORY_REVISION_CONFLICT_ERROR: &str =
    "Shared memory changed since it was read. Read the latest version and save again.";

/// A full-document save lost the race to another writer. The caller should
/// read again (TS `MemoryRevisionConflictError`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{MEMORY_REVISION_CONFLICT_ERROR}")]
pub struct MemoryRevisionConflictError;

impl MemoryRevisionConflictError {
    /// TS error `name`.
    pub const NAME: &'static str = "MemoryRevisionConflictError";
}

/// Store failures. Display strings for the first three variants are the
/// exact TS `Error` messages.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MemoryError {
    #[error(transparent)]
    RevisionConflict(#[from] MemoryRevisionConflictError),
    /// TS `memberKey` throws `Error("Member memory needs its bot")`.
    #[error("Member memory needs its bot")]
    MemberMemoryNeedsBot,
    /// TS `importMarkdown` throws `Error("No memory files to import")`.
    #[error("No memory files to import")]
    NoFilesToImport,
    /// Bot content over the configured ceiling (see
    /// [`DEFAULT_MAX_BYTES`]); manual edits are exempt, as in TS tools.
    #[error("Bot memory content is {actual} bytes, over the {limit} byte limit")]
    ContentTooLarge {
        /// Byte length of the rejected content.
        actual: usize,
        /// Configured byte ceiling.
        limit: usize,
    },
    /// TS `ClientError("FORBIDDEN", ...)` from `assertCanChangeBot`:
    /// only the bot's creator or a Space owner changes a private bot.
    /// The Postgres store raises this on manual edits; the in-memory
    /// twin has no bot-lock table and never does.
    #[error("Only this bot's creator or a Space owner can change this bot's settings.")]
    LockedBotForbidden,
    /// TS `IsolationError` (`Resource not found`): the bot row named by a
    /// manual edit does not exist in the actor's Space.
    #[error("Resource not found")]
    BotNotInSpace,
    /// Postgres failure in the sqlx-backed store (message from sqlx).
    #[error("Memory store database error: {0}")]
    Database(String),
}

/// The durable Markdown memory interface (TS `MemoryStore` in adapter-kit
/// `interfaces.ts`, implemented by `MarkdownMemoryStore`).
///
/// Rust deviations from the TS async shape: methods are synchronous, and
/// `export_markdown`/`import_markdown` exchange `Vec<PortableFile>`
/// instead of async iterables.
pub trait MemoryStore: Send + Sync {
    fn describe(&self) -> AdapterDescriptor<MemoryCapabilities>;
    fn read(
        &self,
        request: &MemoryReadRequest,
        context: &AdapterContext,
    ) -> Result<MemorySnapshot, MemoryError>;
    fn search(
        &self,
        request: &MemorySearchRequest,
        context: &AdapterContext,
    ) -> Result<Vec<MemorySearchResult>, MemoryError>;
    fn commit(
        &self,
        request: &MemoryCommitRequest,
        context: &MemoryEditContext,
    ) -> Result<MemoryRevision, MemoryError>;
    /// Delete one document and its history; `false` when nothing matched.
    fn remove(
        &self,
        request: &MemoryRemoveRequest,
        context: &MemoryEditContext,
    ) -> Result<bool, MemoryError>;
    fn export_markdown(
        &self,
        request: &MemoryExportRequest,
        context: &AdapterContext,
    ) -> Result<Vec<PortableFile>, MemoryError>;
    fn import_markdown(
        &self,
        files: &[PortableFile],
        context: &MemoryEditContext,
    ) -> Result<MemoryRevision, MemoryError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ts_source_recorded() {
        assert_eq!(TS_SOURCE, "packages/memory/src/index.ts");
    }

    #[test]
    fn request_shapes_serialize_with_ts_field_names() {
        let read = MemoryReadRequest {
            scope: MemoryDocumentScope::Member,
            bot_id: Some("bot-1".to_string()),
            member_user_id: Some("user-2".to_string()),
            path: Some("mine.md".to_string()),
        };
        let v: serde_json::Value = serde_json::to_value(&read).unwrap();
        assert_eq!(v["scope"], serde_json::json!("member"));
        let commit = MemoryCommitRequest {
            scope: MemoryDocumentScope::Bot,
            bot_id: Some("bot-1".to_string()),
            member_user_id: None,
            path: "facts.md".to_string(),
            content: "x".to_string(),
            expected_revision: Some(2),
            source_run_id: Some("run-1".to_string()),
            source_thread_id: None,
        };
        let v = serde_json::to_value(&commit).unwrap();
        assert_eq!(v["expectedRevision"], serde_json::json!(2));
        assert_eq!(v["sourceRunId"], serde_json::json!("run-1"));
        assert!(v.get("memberUserId").is_none());
        let err = MemoryError::RevisionConflict(MemoryRevisionConflictError);
        assert_eq!(err.to_string(), MEMORY_REVISION_CONFLICT_ERROR);
    }
}
