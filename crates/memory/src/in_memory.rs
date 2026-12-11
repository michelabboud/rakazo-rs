//! In-memory twin of `MarkdownMemoryStore`
//! (`~/projects/rakazo/packages/memory/src/index.ts`) for emulator/test
//! mode, mirroring the TS `WAKEUP_DRIVER=memory` pattern.
//!
//! Recorded differences from the Prisma store:
//! - Document ids are deterministic (`memory-1`, `memory-2`, …) instead of
//!   Prisma-generated, so tests can assert on them.
//! - The TS locked-bot assert on manual edits (`assertCanChangeLockedBot`)
//!   has no counterpart: there is no bot-lock table in memory. Manual-edit
//!   commits/removes proceed; the Postgres store must restore the assert.
//! - Bot-scope content over the byte ceiling is rejected here (the TS
//!   store itself does not check; TS memory tools check before calling).
//!   Manual edits (`manual_edit`) and user scope are exempt, matching the
//!   TS rule that people can write more by hand.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    AdapterContext, AdapterDescriptor, DEFAULT_MAX_BYTES, MemoryCapabilities, MemoryCommitRequest,
    MemoryDocument, MemoryDocumentScope, MemoryError, MemoryExportRequest, MemoryExportScope,
    MemoryReadRequest, MemoryRemoveRequest, MemoryRevision, MemoryRevisionRecord,
    MemorySearchRequest, MemorySearchResult, MemorySearchScope, MemorySnapshot, MemoryStore,
    PortableFile,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ScopeKey {
    Bot,
    User,
    Member,
}

type DocKey = (String, ScopeKey, Option<String>, Option<String>, String);

#[derive(Debug, Clone)]
struct Doc {
    id: String,
    space_id: String,
    scope: ScopeKey,
    bot_id: Option<String>,
    member_user_id: Option<String>,
    // Stored on create like the TS `userId` column; not part of any key
    // for bot/user scope. The Postgres port reads it back.
    #[allow(dead_code)]
    user_id: String,
    path: String,
    content: String,
    revision: i64,
    updated_at_ms: i64,
    seq: u64,
    history: Vec<MemoryRevisionRecord>,
}

#[derive(Debug, Default)]
struct State {
    docs: HashMap<DocKey, Doc>,
    next_id: u64,
    seq: u64,
}

/// In-memory [`MemoryStore`]: bot/user documents are shared per space,
/// member documents are private to one member with one bot, and every
/// commit appends a revision record atomically under one lock.
#[derive(Debug, Clone)]
pub struct InMemoryMemoryStore {
    state: Arc<Mutex<State>>,
    max_bytes: usize,
}

impl Default for InMemoryMemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryMemoryStore {
    /// Empty store with the default 4 KB bot-memory ceiling.
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }

    /// Empty store with a custom bot-memory ceiling in bytes.
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            max_bytes,
        }
    }

    /// Empty store with the ceiling from `RAKAZO_BOT_MEMORY_MAX_KB`.
    pub fn from_env() -> Self {
        Self::with_max_bytes(crate::bot_memory_max_bytes())
    }

    /// The configured bot-memory ceiling in bytes.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("memory store lock poisoned")
    }

    /// Recorded revisions for one document id, oldest first. Inspection
    /// helper for tests/emulator checks; the TS store keeps the same rows
    /// but exposes no read-history operation.
    pub fn revision_history(&self, document_id: &str) -> Vec<MemoryRevisionRecord> {
        let state = self.lock();
        state
            .docs
            .values()
            .find(|doc| doc.id == document_id)
            .map(|doc| doc.history.clone())
            .unwrap_or_default()
    }
}

/// TS `memberKey`: member memory needs its bot; the member defaults to the
/// context user.
fn member_key_parts(
    bot_id: Option<&str>,
    member_user_id: Option<&str>,
    context: &AdapterContext,
) -> Result<(String, String), MemoryError> {
    let bot = bot_id.ok_or(MemoryError::MemberMemoryNeedsBot)?;
    Ok((
        bot.to_string(),
        member_user_id.unwrap_or(&context.user_id).to_string(),
    ))
}

fn doc_key(
    scope: MemoryDocumentScope,
    request_bot: Option<&str>,
    request_member: Option<&str>,
    path: &str,
    context: &AdapterContext,
) -> Result<DocKey, MemoryError> {
    match scope {
        MemoryDocumentScope::Member => {
            let (bot, member) = member_key_parts(request_bot, request_member, context)?;
            Ok((
                context.space_id.clone(),
                ScopeKey::Member,
                Some(bot),
                Some(member),
                path.to_string(),
            ))
        }
        MemoryDocumentScope::Bot => Ok((
            context.space_id.clone(),
            ScopeKey::Bot,
            request_bot.map(str::to_string),
            None,
            path.to_string(),
        )),
        MemoryDocumentScope::User => Ok((
            context.space_id.clone(),
            ScopeKey::User,
            request_bot.map(str::to_string),
            None,
            path.to_string(),
        )),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// JS `Date.toISOString()` shape: `2026-08-16T10:00:00.000Z`.
fn iso_string(ms: i64) -> String {
    match chrono::DateTime::from_timestamp_millis(ms) {
        Some(dt) => dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        None => "1970-01-01T00:00:00.000Z".to_string(),
    }
}

/// TS `snippet(content, q)` on char indices instead of UTF-16 units.
fn snippet(content: &str, q_lower: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    let lower: String = content.to_lowercase();
    let idx = match lower.find(q_lower) {
        Some(byte_idx) => lower[..byte_idx].chars().count(),
        None => return chars.iter().take(140).collect(),
    };
    let q_len = q_lower.chars().count();
    let start = idx.saturating_sub(40);
    let end = (idx + q_len + 80).min(chars.len());
    chars[start..end].iter().collect()
}

fn snapshot(doc: &Doc) -> MemoryDocument {
    MemoryDocument {
        id: doc.id.clone(),
        path: doc.path.clone(),
        content: doc.content.clone(),
        revision: doc.revision,
        updated_at: Some(iso_string(doc.updated_at_ms)),
    }
}

impl MemoryStore for InMemoryMemoryStore {
    fn describe(&self) -> AdapterDescriptor<MemoryCapabilities> {
        AdapterDescriptor {
            id: "markdown".to_string(),
            contract_version: "1".to_string(),
            adapter_version: "0.1.0".to_string(),
            capabilities: MemoryCapabilities {
                search: true,
                revisions: true,
                markdown_portable: true,
            },
        }
    }

    fn read(
        &self,
        request: &MemoryReadRequest,
        context: &AdapterContext,
    ) -> Result<MemorySnapshot, MemoryError> {
        // Resolve the member key first so a member read without a bot
        // fails exactly like TS `memberKey`.
        let member_parts = if request.scope == MemoryDocumentScope::Member {
            Some(member_key_parts(
                request.bot_id.as_deref(),
                request.member_user_id.as_deref(),
                context,
            )?)
        } else {
            None
        };
        let state = self.lock();
        let mut docs: Vec<&Doc> = state
            .docs
            .values()
            .filter(|doc| {
                if doc.space_id != context.space_id {
                    return false;
                }
                let scope_ok = match request.scope {
                    MemoryDocumentScope::Member => {
                        let (bot, member) = member_parts.as_ref().expect("resolved above");
                        doc.scope == ScopeKey::Member
                            && doc.bot_id.as_deref() == Some(bot.as_str())
                            && doc.member_user_id.as_deref() == Some(member.as_str())
                    }
                    MemoryDocumentScope::Bot => doc.scope == ScopeKey::Bot,
                    MemoryDocumentScope::User => doc.scope == ScopeKey::User,
                };
                scope_ok
                    && request
                        .bot_id
                        .as_ref()
                        .is_none_or(|b| doc.bot_id.as_deref() == Some(b.as_str()))
            })
            .filter(|doc| request.path.as_ref().is_none_or(|p| doc.path == *p))
            .collect();
        // TS orderBy: updatedAt desc, path asc. Seq breaks residual ties
        // (same millisecond and path across bots) deterministically.
        docs.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| b.seq.cmp(&a.seq))
        });
        Ok(MemorySnapshot {
            documents: docs.iter().map(|doc| snapshot(doc)).collect(),
        })
    }

    fn search(
        &self,
        request: &MemorySearchRequest,
        context: &AdapterContext,
    ) -> Result<Vec<MemorySearchResult>, MemoryError> {
        // TS searches only the space (bot/user) documents, never member
        // documents. Substring match on content or path, score 1.
        let state = self.lock();
        let mut docs: Vec<&Doc> = state
            .docs
            .values()
            .filter(|doc| doc.space_id == context.space_id && doc.scope != ScopeKey::Member)
            .filter(|doc| match request.scope {
                MemorySearchScope::All => true,
                MemorySearchScope::Bot => doc.scope == ScopeKey::Bot,
                MemorySearchScope::User => doc.scope == ScopeKey::User,
            })
            .filter(|doc| {
                request
                    .bot_id
                    .as_ref()
                    .is_none_or(|b| doc.bot_id.as_deref() == Some(b.as_str()))
            })
            .collect();
        docs.sort_by_key(|doc| doc.seq);
        let q = request.query.to_lowercase();
        Ok(docs
            .into_iter()
            .filter(|doc| {
                doc.content.to_lowercase().contains(&q) || doc.path.to_lowercase().contains(&q)
            })
            .map(|doc| MemorySearchResult {
                path: doc.path.clone(),
                snippet: snippet(&doc.content, &q),
                score: 1.0,
            })
            .collect())
    }

    fn commit(
        &self,
        request: &MemoryCommitRequest,
        context: &crate::MemoryEditContext,
    ) -> Result<MemoryRevision, MemoryError> {
        if request.scope == MemoryDocumentScope::Bot && !context.manual_edit {
            let actual = request.content.len();
            if actual > self.max_bytes {
                return Err(MemoryError::ContentTooLarge {
                    actual,
                    limit: self.max_bytes,
                });
            }
        }
        let key = doc_key(
            request.scope,
            request.bot_id.as_deref(),
            request.member_user_id.as_deref(),
            &request.path,
            context,
        )?;
        let (_, scope, bot, member, _) = &key;
        let scope_key = scope.clone();
        let bot_id = bot.clone();
        let member_user_id = member.clone();
        let mut state = self.lock();
        state.seq += 1;
        let seq = state.seq;
        if !state.docs.contains_key(&key) {
            state.next_id += 1;
            let id = format!("memory-{}", state.next_id);
            state.docs.insert(
                key.clone(),
                Doc {
                    id,
                    space_id: context.space_id.clone(),
                    scope: scope_key,
                    bot_id,
                    member_user_id,
                    user_id: context.user_id.clone(),
                    path: request.path.clone(),
                    content: String::new(),
                    revision: 0,
                    updated_at_ms: 0,
                    seq: 0,
                    history: Vec::new(),
                },
            );
        }
        let doc = state.docs.get_mut(&key).expect("inserted above");
        if let Some(expected) = request.expected_revision
            && doc.revision != expected
        {
            return Err(MemoryError::RevisionConflict(
                crate::MemoryRevisionConflictError,
            ));
        }
        doc.content = request.content.clone();
        doc.revision += 1;
        doc.updated_at_ms = now_ms();
        doc.seq = seq;
        doc.history.push(MemoryRevisionRecord {
            document_id: doc.id.clone(),
            revision: doc.revision,
            content: request.content.clone(),
            source_run_id: request.source_run_id.clone(),
            source_thread_id: request.source_thread_id.clone(),
        });
        Ok(MemoryRevision {
            id: doc.id.clone(),
            path: doc.path.clone(),
            revision: doc.revision,
            content: doc.content.clone(),
        })
    }

    fn remove(
        &self,
        request: &MemoryRemoveRequest,
        context: &crate::MemoryEditContext,
    ) -> Result<bool, MemoryError> {
        let key = doc_key(
            request.scope,
            request.bot_id.as_deref(),
            request.member_user_id.as_deref(),
            &request.path,
            context,
        )?;
        let mut state = self.lock();
        let id_matches = match state.docs.get(&key) {
            Some(doc) => request.id.as_ref().is_none_or(|id| doc.id == *id),
            None => return Ok(false),
        };
        if !id_matches {
            return Ok(false);
        }
        Ok(state.docs.remove(&key).is_some())
    }

    fn export_markdown(
        &self,
        request: &MemoryExportRequest,
        context: &AdapterContext,
    ) -> Result<Vec<PortableFile>, MemoryError> {
        // TS: `scope: "all"` exports as `"user"`.
        let scope = match request.scope {
            MemoryExportScope::All => MemoryDocumentScope::User,
            MemoryExportScope::Bot => MemoryDocumentScope::Bot,
            MemoryExportScope::User => MemoryDocumentScope::User,
        };
        let snapshot = self.read(
            &MemoryReadRequest {
                scope,
                bot_id: request.bot_id.clone(),
                member_user_id: None,
                path: None,
            },
            context,
        )?;
        Ok(snapshot
            .documents
            .into_iter()
            .map(|doc| PortableFile {
                path: doc.path,
                content: doc.content.into_bytes(),
            })
            .collect())
    }

    fn import_markdown(
        &self,
        files: &[PortableFile],
        context: &crate::MemoryEditContext,
    ) -> Result<MemoryRevision, MemoryError> {
        let mut last: Option<MemoryRevision> = None;
        for file in files {
            last = Some(self.commit(
                &MemoryCommitRequest {
                    scope: MemoryDocumentScope::User,
                    bot_id: None,
                    member_user_id: None,
                    path: file.path.clone(),
                    content: String::from_utf8_lossy(&file.content).into_owned(),
                    expected_revision: None,
                    source_run_id: None,
                    source_thread_id: None,
                },
                context,
            )?);
        }
        last.ok_or(MemoryError::NoFilesToImport)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DEFAULT_MAX_BYTES, MemoryError, MemoryRevisionConflictError};

    fn ctx(space: &str, user: &str) -> AdapterContext {
        AdapterContext {
            operation_id: "op-1".to_string(),
            trace_id: "op-1".to_string(),
            space_id: space.to_string(),
            user_id: user.to_string(),
            bot_id: None,
            run_id: None,
            manual_edit: false,
        }
    }

    fn commit_req(
        scope: MemoryDocumentScope,
        bot: Option<&str>,
        path: &str,
        content: &str,
    ) -> MemoryCommitRequest {
        MemoryCommitRequest {
            scope,
            bot_id: bot.map(str::to_string),
            member_user_id: None,
            path: path.to_string(),
            content: content.to_string(),
            expected_revision: None,
            source_run_id: None,
            source_thread_id: None,
        }
    }

    fn read_req(
        scope: MemoryDocumentScope,
        bot: Option<&str>,
        path: Option<&str>,
    ) -> MemoryReadRequest {
        MemoryReadRequest {
            scope,
            bot_id: bot.map(str::to_string),
            member_user_id: None,
            path: path.map(str::to_string),
        }
    }

    #[test]
    fn describe_matches_markdown_store() {
        let store = InMemoryMemoryStore::new();
        let d = store.describe();
        assert_eq!(d.id, "markdown");
        assert_eq!(d.contract_version, "1");
        assert_eq!(d.adapter_version, "0.1.0");
        assert!(
            d.capabilities.search && d.capabilities.revisions && d.capabilities.markdown_portable
        );
    }

    #[test]
    fn commit_then_read_roundtrip_increments_revision() {
        let store = InMemoryMemoryStore::new();
        let c = ctx("space-1", "user-1");
        let first = store
            .commit(
                &commit_req(
                    MemoryDocumentScope::Bot,
                    Some("bot-1"),
                    "facts.md",
                    "A fact",
                ),
                &c,
            )
            .unwrap();
        assert_eq!(first.revision, 1);
        assert_eq!(first.path, "facts.md");
        let second = store
            .commit(
                &commit_req(
                    MemoryDocumentScope::Bot,
                    Some("bot-1"),
                    "facts.md",
                    "A newer fact",
                ),
                &c,
            )
            .unwrap();
        assert_eq!(second.revision, 2);
        assert_eq!(second.id, first.id);
        let snap = store
            .read(&read_req(MemoryDocumentScope::Bot, Some("bot-1"), None), &c)
            .unwrap();
        assert_eq!(snap.documents.len(), 1);
        let doc = &snap.documents[0];
        assert_eq!(doc.id, first.id);
        assert_eq!(doc.content, "A newer fact");
        assert_eq!(doc.revision, 2);
        let updated = doc.updated_at.as_deref().expect("updatedAt present");
        assert!(updated.ends_with('Z') && updated.len() == 24, "{updated}");
        // Path filter.
        let filtered = store
            .read(
                &read_req(MemoryDocumentScope::Bot, Some("bot-1"), Some("facts.md")),
                &c,
            )
            .unwrap();
        assert_eq!(filtered.documents.len(), 1);
        let miss = store
            .read(
                &read_req(MemoryDocumentScope::Bot, Some("bot-1"), Some("nope.md")),
                &c,
            )
            .unwrap();
        assert!(miss.documents.is_empty());
    }

    #[test]
    fn revision_conflict_on_stale_expected_revision() {
        let store = InMemoryMemoryStore::new();
        let c = ctx("space-1", "user-1");
        store
            .commit(
                &commit_req(MemoryDocumentScope::User, None, "shared.md", "v1"),
                &c,
            )
            .unwrap();
        let mut stale = commit_req(MemoryDocumentScope::User, None, "shared.md", "v2");
        stale.expected_revision = Some(0);
        let err = store.commit(&stale, &c).unwrap_err();
        assert_eq!(
            err,
            MemoryError::RevisionConflict(MemoryRevisionConflictError)
        );
        assert_eq!(
            err.to_string(),
            "Shared memory changed since it was read. Read the latest version and save again."
        );
        assert_eq!(
            MemoryRevisionConflictError::NAME,
            "MemoryRevisionConflictError"
        );
        let mut correct = commit_req(MemoryDocumentScope::User, None, "shared.md", "v2");
        correct.expected_revision = Some(1);
        assert_eq!(store.commit(&correct, &c).unwrap().revision, 2);
        // Missing document counts as revision 0.
        let mut create = commit_req(MemoryDocumentScope::User, None, "new.md", "v1");
        create.expected_revision = Some(0);
        assert_eq!(store.commit(&create, &c).unwrap().revision, 1);
        let mut bad_create = commit_req(MemoryDocumentScope::User, None, "other.md", "v1");
        bad_create.expected_revision = Some(1);
        assert!(matches!(
            store.commit(&bad_create, &c),
            Err(MemoryError::RevisionConflict(_))
        ));
    }

    #[test]
    fn spaces_are_isolated() {
        let store = InMemoryMemoryStore::new();
        let a = ctx("space-a", "user-1");
        let b = ctx("space-b", "user-1");
        store
            .commit(
                &commit_req(MemoryDocumentScope::User, None, "x.md", "in a"),
                &a,
            )
            .unwrap();
        let in_b = store
            .read(&read_req(MemoryDocumentScope::User, None, None), &b)
            .unwrap();
        assert!(in_b.documents.is_empty());
        let hits = store
            .search(
                &MemorySearchRequest {
                    query: "in a".to_string(),
                    scope: MemorySearchScope::All,
                    bot_id: None,
                },
                &b,
            )
            .unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn member_scope_needs_bot_and_is_private_per_member() {
        let store = InMemoryMemoryStore::new();
        let c = ctx("space-1", "user-1");
        let no_bot = commit_req(MemoryDocumentScope::Member, None, "mine.md", "secret");
        let err = store.commit(&no_bot, &c).unwrap_err();
        assert_eq!(err, MemoryError::MemberMemoryNeedsBot);
        assert_eq!(err.to_string(), "Member memory needs its bot");
        let read_no_bot = store
            .read(&read_req(MemoryDocumentScope::Member, None, None), &c)
            .unwrap_err();
        assert_eq!(read_no_bot, MemoryError::MemberMemoryNeedsBot);

        store
            .commit(
                &commit_req(
                    MemoryDocumentScope::Member,
                    Some("bot-1"),
                    "mine.md",
                    "user-1 note",
                ),
                &c,
            )
            .unwrap();
        let other = ctx("space-1", "user-2");
        let mut other_req = commit_req(
            MemoryDocumentScope::Member,
            Some("bot-1"),
            "mine.md",
            "user-2 note",
        );
        other_req.member_user_id = Some("user-2".to_string());
        store.commit(&other_req, &other).unwrap();
        let mine = store
            .read(
                &read_req(MemoryDocumentScope::Member, Some("bot-1"), None),
                &c,
            )
            .unwrap();
        assert_eq!(mine.documents.len(), 1);
        assert_eq!(mine.documents[0].content, "user-1 note");
        let mut read_other = read_req(MemoryDocumentScope::Member, Some("bot-1"), None);
        read_other.member_user_id = Some("user-2".to_string());
        let theirs = store.read(&read_other, &c).unwrap();
        assert_eq!(theirs.documents.len(), 1);
        assert_eq!(theirs.documents[0].content, "user-2 note");
    }

    #[test]
    fn read_orders_most_recently_updated_first() {
        let store = InMemoryMemoryStore::new();
        let c = ctx("space-1", "user-1");
        store
            .commit(
                &commit_req(MemoryDocumentScope::User, None, "one.md", "1"),
                &c,
            )
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        store
            .commit(
                &commit_req(MemoryDocumentScope::User, None, "two.md", "2"),
                &c,
            )
            .unwrap();
        let snap = store
            .read(&read_req(MemoryDocumentScope::User, None, None), &c)
            .unwrap();
        assert_eq!(
            snap.documents
                .iter()
                .map(|d| d.path.as_str())
                .collect::<Vec<_>>(),
            vec!["two.md", "one.md"]
        );
    }

    #[test]
    fn search_is_case_insensitive_substring_with_snippet_and_score_one() {
        let store = InMemoryMemoryStore::new();
        let c = ctx("space-1", "user-1");
        let long = format!("{}needle here{}", "x".repeat(100), "y".repeat(100));
        store
            .commit(
                &commit_req(MemoryDocumentScope::Bot, Some("bot-1"), "notes.md", &long),
                &c,
            )
            .unwrap();
        store
            .commit(
                &commit_req(
                    MemoryDocumentScope::User,
                    None,
                    "needle-path.md",
                    "nothing alike",
                ),
                &c,
            )
            .unwrap();
        store
            .commit(
                &commit_req(
                    MemoryDocumentScope::Member,
                    Some("bot-1"),
                    "member.md",
                    "needle member",
                ),
                &c,
            )
            .unwrap();
        let hits = store
            .search(
                &MemorySearchRequest {
                    query: "NEEDLE".to_string(),
                    scope: MemorySearchScope::All,
                    bot_id: None,
                },
                &c,
            )
            .unwrap();
        // Member documents are never searched (TS reads memoryDocument only).
        assert_eq!(hits.len(), 2, "{hits:?}");
        let by_path: std::collections::HashMap<&str, &MemorySearchResult> =
            hits.iter().map(|h| (h.path.as_str(), h)).collect();
        let notes = by_path["notes.md"];
        assert_eq!(notes.score, 1.0);
        assert!(notes.snippet.contains("needle here"), "{}", notes.snippet);
        assert!(notes.snippet.len() < long.len(), "snippet windowed");
        let path_hit = by_path["needle-path.md"];
        assert_eq!(path_hit.snippet, "nothing alike");
        // Scope and bot filters.
        let bot_hits = store
            .search(
                &MemorySearchRequest {
                    query: "needle".to_string(),
                    scope: MemorySearchScope::Bot,
                    bot_id: Some("bot-1".to_string()),
                },
                &c,
            )
            .unwrap();
        assert_eq!(bot_hits.len(), 1);
        assert_eq!(bot_hits[0].path, "notes.md");
        let wrong_bot = store
            .search(
                &MemorySearchRequest {
                    query: "needle".to_string(),
                    scope: MemorySearchScope::Bot,
                    bot_id: Some("bot-2".to_string()),
                },
                &c,
            )
            .unwrap();
        assert!(wrong_bot.is_empty());
    }

    #[test]
    fn remove_by_path_and_id() {
        let store = InMemoryMemoryStore::new();
        let c = ctx("space-1", "user-1");
        let rev = store
            .commit(
                &commit_req(MemoryDocumentScope::Bot, Some("bot-1"), "gone.md", "bye"),
                &c,
            )
            .unwrap();
        let wrong_id = MemoryRemoveRequest {
            id: Some("memory-999".to_string()),
            scope: MemoryDocumentScope::Bot,
            bot_id: Some("bot-1".to_string()),
            member_user_id: None,
            path: "gone.md".to_string(),
        };
        assert!(!store.remove(&wrong_id, &c).unwrap());
        let by_id = MemoryRemoveRequest {
            id: Some(rev.id.clone()),
            scope: MemoryDocumentScope::Bot,
            bot_id: Some("bot-1".to_string()),
            member_user_id: None,
            path: "gone.md".to_string(),
        };
        assert!(store.remove(&by_id, &c).unwrap());
        // Already gone (and history cascades with the document).
        assert!(!store.remove(&by_id, &c).unwrap());
        assert!(store.revision_history(&rev.id).is_empty());
        // Missing user document: false, bot memory untouched.
        store
            .commit(
                &commit_req(MemoryDocumentScope::Bot, Some("bot-1"), "keep.md", "stay"),
                &c,
            )
            .unwrap();
        let missing = MemoryRemoveRequest {
            id: Some("missing".to_string()),
            scope: MemoryDocumentScope::User,
            bot_id: None,
            member_user_id: None,
            path: "keep.md".to_string(),
        };
        assert!(!store.remove(&missing, &c).unwrap());
        let snap = store
            .read(
                &read_req(MemoryDocumentScope::Bot, Some("bot-1"), Some("keep.md")),
                &c,
            )
            .unwrap();
        assert_eq!(snap.documents.len(), 1);
    }

    #[test]
    fn export_and_import_roundtrip_and_empty_import_error() {
        let store = InMemoryMemoryStore::new();
        let c = ctx("space-1", "user-1");
        store
            .commit(
                &commit_req(MemoryDocumentScope::User, None, "a.md", "# A"),
                &c,
            )
            .unwrap();
        store
            .commit(
                &commit_req(MemoryDocumentScope::Bot, Some("bot-1"), "b.md", "# B"),
                &c,
            )
            .unwrap();
        // `all` exports as `user` (TS exportMarkdown mapping).
        let files = store
            .export_markdown(
                &MemoryExportRequest {
                    scope: MemoryExportScope::All,
                    bot_id: None,
                },
                &c,
            )
            .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "a.md");
        assert_eq!(files[0].content, b"# A");

        let empty_err = store.import_markdown(&[], &c).unwrap_err();
        assert_eq!(empty_err, MemoryError::NoFilesToImport);
        assert_eq!(empty_err.to_string(), "No memory files to import");

        let other = InMemoryMemoryStore::new();
        let last = other
            .import_markdown(
                &[
                    PortableFile {
                        path: "a.md".to_string(),
                        content: b"# A".to_vec(),
                    },
                    PortableFile {
                        path: "b.md".to_string(),
                        content: b"# B2".to_vec(),
                    },
                ],
                &c,
            )
            .unwrap();
        assert_eq!(last.path, "b.md");
        assert_eq!(last.content, "# B2");
        let snap = other
            .read(&read_req(MemoryDocumentScope::User, None, None), &c)
            .unwrap();
        assert_eq!(snap.documents.len(), 2);
    }

    #[test]
    fn commit_records_revision_history_with_sources() {
        let store = InMemoryMemoryStore::new();
        let c = ctx("space-1", "user-1");
        let mut first = commit_req(MemoryDocumentScope::User, None, "h.md", "one");
        first.source_run_id = Some("run-1".to_string());
        first.source_thread_id = Some("thread-1".to_string());
        let rev = store.commit(&first, &c).unwrap();
        let mut second = commit_req(MemoryDocumentScope::User, None, "h.md", "two");
        second.source_run_id = Some("run-2".to_string());
        store.commit(&second, &c).unwrap();
        let history = store.revision_history(&rev.id);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].revision, 1);
        assert_eq!(history[0].content, "one");
        assert_eq!(history[0].source_run_id.as_deref(), Some("run-1"));
        assert_eq!(history[0].source_thread_id.as_deref(), Some("thread-1"));
        assert_eq!(history[1].revision, 2);
        assert_eq!(history[1].content, "two");
        assert_eq!(history[1].source_run_id.as_deref(), Some("run-2"));
        assert!(store.revision_history("memory-999").is_empty());
    }

    #[test]
    fn bots_do_not_share_documents_at_the_same_path() {
        let store = InMemoryMemoryStore::new();
        let c = ctx("space-1", "user-1");
        store
            .commit(
                &commit_req(
                    MemoryDocumentScope::Bot,
                    Some("bot-1"),
                    "MEMORY.md",
                    "bot one",
                ),
                &c,
            )
            .unwrap();
        store
            .commit(
                &commit_req(
                    MemoryDocumentScope::Bot,
                    Some("bot-2"),
                    "MEMORY.md",
                    "bot two",
                ),
                &c,
            )
            .unwrap();
        let one = store
            .read(&read_req(MemoryDocumentScope::Bot, Some("bot-1"), None), &c)
            .unwrap();
        assert_eq!(one.documents.len(), 1);
        assert_eq!(one.documents[0].content, "bot one");
        let all_bots = store
            .read(&read_req(MemoryDocumentScope::Bot, None, None), &c)
            .unwrap();
        assert_eq!(all_bots.documents.len(), 2);
    }

    #[test]
    fn bot_memory_ceiling_defaults_to_4kb_and_manual_edits_bypass() {
        assert_eq!(DEFAULT_MAX_BYTES, 4096);
        let store = InMemoryMemoryStore::new();
        let c = ctx("space-1", "user-1");
        let big = "x".repeat(DEFAULT_MAX_BYTES + 1);
        let err = store
            .commit(
                &commit_req(MemoryDocumentScope::Bot, Some("bot-1"), "big.md", &big),
                &c,
            )
            .unwrap_err();
        assert_eq!(
            err,
            MemoryError::ContentTooLarge {
                actual: DEFAULT_MAX_BYTES + 1,
                limit: DEFAULT_MAX_BYTES,
            }
        );
        // Exactly at the ceiling fits.
        let exact = "x".repeat(DEFAULT_MAX_BYTES);
        store
            .commit(
                &commit_req(MemoryDocumentScope::Bot, Some("bot-1"), "exact.md", &exact),
                &c,
            )
            .unwrap();
        // People can still write more by hand (manual edit).
        let mut manual = ctx("space-1", "user-1");
        manual.manual_edit = true;
        store
            .commit(
                &commit_req(MemoryDocumentScope::Bot, Some("bot-1"), "big.md", &big),
                &manual,
            )
            .unwrap();
        // User scope has no ceiling.
        store
            .commit(
                &commit_req(MemoryDocumentScope::User, None, "big.md", &big),
                &c,
            )
            .unwrap();
        // Custom ceiling.
        let small = InMemoryMemoryStore::with_max_bytes(8);
        assert_eq!(small.max_bytes(), 8);
        assert!(
            small
                .commit(
                    &commit_req(MemoryDocumentScope::Bot, Some("bot-1"), "s.md", "123456789"),
                    &c,
                )
                .is_err()
        );
    }

    #[test]
    fn env_limit_parsing_mirrors_ts() {
        use crate::bot_memory_max_bytes_from_env;
        assert_eq!(bot_memory_max_bytes_from_env(None), 4096);
        assert_eq!(bot_memory_max_bytes_from_env(Some("")), 4096);
        assert_eq!(bot_memory_max_bytes_from_env(Some("   ")), 4096);
        assert_eq!(bot_memory_max_bytes_from_env(Some("32")), 32 * 1024);
        assert_eq!(bot_memory_max_bytes_from_env(Some(" 32 ")), 32 * 1024);
        assert_eq!(bot_memory_max_bytes_from_env(Some("1")), 1024);
        for bad in ["0", "-5", "12.5", "lots"] {
            assert_eq!(bot_memory_max_bytes_from_env(Some(bad)), 4096, "{bad}");
        }
    }

    #[test]
    fn usable_as_trait_object() {
        let store: Box<dyn MemoryStore> = Box::new(InMemoryMemoryStore::new());
        let c = ctx("space-1", "user-1");
        store
            .commit(
                &commit_req(MemoryDocumentScope::User, None, "t.md", "via trait"),
                &c,
            )
            .unwrap();
        let snap = store
            .read(&read_req(MemoryDocumentScope::User, None, None), &c)
            .unwrap();
        assert_eq!(snap.documents[0].content, "via trait");
    }
}
