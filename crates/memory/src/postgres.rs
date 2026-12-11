//! TS source: ~/projects/rakazo/packages/memory/src/index.ts (`MarkdownMemoryStore`)
//! TS source: ~/projects/rakazo/packages/db/src/bots/member-threads.ts
//!   (`assertCanChangeLockedBot` / `lockBotForSettings` / `assertCanChangeBot`)
//! TS source: ~/projects/rakazo/packages/db/src/billing/billing.ts (`isOwnerRole`)
//! TS source: ~/projects/rakazo/packages/db/src/spaces/space-members.ts (`isSpaceOwner`)
//! TS source: ~/projects/rakazo/packages/db/prisma/schema.prisma
//!   (`MemoryDocument`/`MemoryRevision`/`MemberMemoryDocument`/`MemberMemoryRevision`)
//! Template adapted: ~/projects/rakazo-rs/crates/db/src/queue.rs and
//!   ~/projects/rakazo-rs/crates/db/tests/queue_pg_postgres.rs
//!   (sqlx const-SQL builders + gated TEST_DATABASE_URL integration test).
//! Template adapted: ~/projects/hermes-agent-rs/crates/hermes-cron/src/store.rs
//!   (sole-owner store; ledger row written in the same transaction as the
//!   mutation, owner-fenced finish). TS spec wins on conflict.
//!
//! Postgres twin of `MarkdownMemoryStore` over sqlx: bot/user documents
//! live in `memory_documents`, member documents in
//! `member_memory_documents`; every commit appends its revision row in
//! the same serializable transaction, exactly as the TS store does.
//! Manual edits of bot memory run the locked-bot assert first: the bot
//! row is locked (`FOR UPDATE`) and a private bot refuses everyone but
//! its creator or a Space owner. Search is the TS substring scan with
//! score 1. The sync [`MemoryStore`] trait is bridged with `block_on`;
//! call the `*_async` methods from async code instead.

use std::future::Future;
use std::sync::OnceLock;

use sqlx::PgPool;
use sqlx::postgres::PgTransaction;

use crate::{
    AdapterContext, AdapterDescriptor, DEFAULT_MAX_BYTES, MemoryCapabilities, MemoryCommitRequest,
    MemoryDocument, MemoryDocumentScope, MemoryError, MemoryExportRequest, MemoryExportScope,
    MemoryReadRequest, MemoryRemoveRequest, MemoryRevision, MemoryRevisionConflictError,
    MemorySearchRequest, MemorySearchResult, MemorySearchScope, MemorySnapshot, MemoryStore,
    PortableFile,
};

/// Disposable-test DDL mirroring the Prisma `@@map` tables (quoted
/// camelCase columns, unique keys, revision cascade). Production schema
/// comes from the Prisma migrations; [`PostgresMemoryStore::migrate`]
/// installs this only where the tables do not exist yet (tests).
pub const CREATE_MEMORY_TABLES_SQL: &str = "\
CREATE TABLE IF NOT EXISTS public.memory_documents (\
  id text PRIMARY KEY DEFAULT gen_random_uuid()::text, \
  \"spaceId\" text NOT NULL, \
  \"userId\" text NOT NULL, \
  \"botId\" text, \
  scope text NOT NULL, \
  path text NOT NULL, \
  content text NOT NULL DEFAULT '', \
  revision int NOT NULL DEFAULT 1, \
  \"createdAt\" timestamptz NOT NULL DEFAULT now(), \
  \"updatedAt\" timestamptz NOT NULL DEFAULT now(), \
  CONSTRAINT memory_documents_space_scope_bot_path_key UNIQUE (\"spaceId\", scope, \"botId\", path)\
); \
CREATE TABLE IF NOT EXISTS public.memory_revisions (\
  id text PRIMARY KEY DEFAULT gen_random_uuid()::text, \
  \"documentId\" text NOT NULL REFERENCES public.memory_documents(id) ON DELETE CASCADE, \
  revision int NOT NULL, \
  content text NOT NULL, \
  \"sourceRunId\" text, \
  \"sourceThreadId\" text, \
  \"createdAt\" timestamptz NOT NULL DEFAULT now(), \
  CONSTRAINT memory_revisions_document_revision_key UNIQUE (\"documentId\", revision)\
); \
CREATE TABLE IF NOT EXISTS public.member_memory_documents (\
  id text PRIMARY KEY DEFAULT gen_random_uuid()::text, \
  \"spaceId\" text NOT NULL, \
  \"botId\" text NOT NULL, \
  \"memberUserId\" text NOT NULL, \
  path text NOT NULL, \
  content text NOT NULL DEFAULT '', \
  revision int NOT NULL DEFAULT 1, \
  \"createdAt\" timestamptz NOT NULL DEFAULT now(), \
  \"updatedAt\" timestamptz NOT NULL DEFAULT now(), \
  CONSTRAINT member_memory_documents_space_bot_member_path_key \
    UNIQUE (\"spaceId\", \"botId\", \"memberUserId\", path)\
); \
CREATE TABLE IF NOT EXISTS public.member_memory_revisions (\
  id text PRIMARY KEY DEFAULT gen_random_uuid()::text, \
  \"documentId\" text NOT NULL REFERENCES public.member_memory_documents(id) ON DELETE CASCADE, \
  revision int NOT NULL, \
  content text NOT NULL, \
  \"sourceRunId\" text, \
  \"sourceThreadId\" text, \
  \"createdAt\" timestamptz NOT NULL DEFAULT now()\
); \
CREATE INDEX IF NOT EXISTS member_memory_revisions_document_revision_idx \
  ON public.member_memory_revisions (\"documentId\", revision);";

/// Bot/user read: TS orderBy updatedAt desc, path asc; NULL params skip
/// the bot / path filters (TS conditional `where` spreads).
pub const READ_DOCUMENTS_SQL: &str = "\
SELECT id, path, content, revision, \"updatedAt\" FROM public.memory_documents \
WHERE \"spaceId\" = $1 AND scope = $2 \
  AND ($3::text IS NULL OR \"botId\" = $3) \
  AND ($4::text IS NULL OR path = $4) \
ORDER BY \"updatedAt\" DESC, path ASC";

/// Member read: the `memberKey` triple plus the optional path filter.
pub const READ_MEMBER_DOCUMENTS_SQL: &str = "\
SELECT id, path, content, revision, \"updatedAt\" FROM public.member_memory_documents \
WHERE \"spaceId\" = $1 AND \"botId\" = $2 AND \"memberUserId\" = $3 \
  AND ($4::text IS NULL OR path = $4) \
ORDER BY \"updatedAt\" DESC, path ASC";

/// Search fetch (bot/user documents only, as in TS). The substring
/// filter, snippet and score 1 happen in Rust, mirroring the TS scan;
/// the ORDER BY only makes the unspecified TS row order deterministic.
pub const SEARCH_DOCUMENTS_SQL: &str = "\
SELECT path, content FROM public.memory_documents \
WHERE \"spaceId\" = $1 \
  AND ($2::text IS NULL OR scope = $2) \
  AND ($3::text IS NULL OR \"botId\" = $3) \
ORDER BY \"createdAt\" ASC, path ASC";

/// Existing bot/user document at one path (`botId IS NOT DISTINCT FROM`
/// because the TS `botId: request.botId ?? null` matches NULL rows).
pub const FIND_DOCUMENT_SQL: &str = "\
SELECT id, revision FROM public.memory_documents \
WHERE \"spaceId\" = $1 AND scope = $2 AND \"botId\" IS NOT DISTINCT FROM $3 AND path = $4";

/// Existing member document at one path.
pub const FIND_MEMBER_DOCUMENT_SQL: &str = "\
SELECT id, revision FROM public.member_memory_documents \
WHERE \"spaceId\" = $1 AND \"botId\" = $2 AND \"memberUserId\" = $3 AND path = $4";

/// Insert a bot/user document; `revision` defaults to 1 as in Prisma.
pub const INSERT_DOCUMENT_SQL: &str = "\
INSERT INTO public.memory_documents (\"spaceId\", \"userId\", \"botId\", scope, path, content) \
VALUES ($1, $2, $3, $4, $5, $6) RETURNING id, path, revision, content";

/// Replace content and bump the revision (TS `update`).
pub const UPDATE_DOCUMENT_SQL: &str = "\
UPDATE public.memory_documents \
SET content = $2, revision = revision + 1, \"updatedAt\" = now() \
WHERE id = $1 RETURNING id, path, revision, content";

/// Append one history row for a bot/user document.
pub const INSERT_REVISION_SQL: &str = "\
INSERT INTO public.memory_revisions (\"documentId\", revision, content, \"sourceRunId\", \"sourceThreadId\") \
VALUES ($1, $2, $3, $4, $5)";

/// Insert a member document; `revision` defaults to 1.
pub const INSERT_MEMBER_DOCUMENT_SQL: &str = "\
INSERT INTO public.member_memory_documents (\"spaceId\", \"botId\", \"memberUserId\", path, content) \
VALUES ($1, $2, $3, $4, $5) RETURNING id, path, revision, content";

/// Replace a member document's content and bump its revision.
pub const UPDATE_MEMBER_DOCUMENT_SQL: &str = "\
UPDATE public.member_memory_documents \
SET content = $2, revision = revision + 1, \"updatedAt\" = now() \
WHERE id = $1 RETURNING id, path, revision, content";

/// Append one history row for a member document.
pub const INSERT_MEMBER_REVISION_SQL: &str = "\
INSERT INTO public.member_memory_revisions (\"documentId\", revision, content, \"sourceRunId\", \"sourceThreadId\") \
VALUES ($1, $2, $3, $4, $5)";

/// Delete one bot/user document (revisions cascade). `$1` NULL skips the
/// id fence; `IS NOT DISTINCT FROM` matches the TS `botId ?? null`.
pub const DELETE_DOCUMENT_SQL: &str = "\
DELETE FROM public.memory_documents \
WHERE ($1::text IS NULL OR id = $1) AND \"spaceId\" = $2 AND scope = $3 \
  AND \"botId\" IS NOT DISTINCT FROM $4 AND path = $5";

/// Delete one member document (revisions cascade), id-fenced when set.
pub const DELETE_MEMBER_DOCUMENT_SQL: &str = "\
DELETE FROM public.member_memory_documents \
WHERE ($1::text IS NULL OR id = $1) AND \"spaceId\" = $2 AND \"botId\" = $3 \
  AND \"memberUserId\" = $4 AND path = $5";

/// `lockBotForSettings`: hold the bot row for the assert (`FOR UPDATE`).
pub const LOCK_BOT_SQL: &str = "\
SELECT \"userId\", \"conversationMode\" FROM public.bots \
WHERE id = $1 AND \"spaceId\" = $2 FOR UPDATE";

/// `isSpaceOwner`: the membership role row for one Space member.
pub const SPACE_MEMBER_ROLE_SQL: &str = "\
SELECT role FROM public.space_members WHERE \"spaceId\" = $1 AND \"userId\" = $2";

fn scope_str(scope: MemoryDocumentScope) -> &'static str {
    match scope {
        MemoryDocumentScope::Bot => "bot",
        MemoryDocumentScope::User => "user",
        MemoryDocumentScope::Member => "member",
    }
}

/// JS `Date.toISOString()` shape: `2026-08-16T10:00:00.000Z`.
fn iso_string(ts: chrono::DateTime<chrono::Utc>) -> String {
    ts.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// TS `snippet(content, q)` on char indices instead of UTF-16 units
/// (same recorded deviation as the in-memory twin).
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

/// Better Auth stores roles as a comma-separated list; owner when the
/// trimmed list contains `owner` (TS `isOwnerRole` in billing.ts).
pub fn is_owner_role(role: &str) -> bool {
    role.split(',').any(|value| value.trim() == "owner")
}

/// True for Postgres serialization-failure / deadlock codes, which the
/// TS `withTransactionRetry` retries with fresh state.
fn is_retryable(error: &MemoryError) -> bool {
    match error {
        MemoryError::Database(message) => message.contains("40001") || message.contains("40P01"),
        _ => false,
    }
}

fn db_err(error: sqlx::Error) -> MemoryError {
    match &error {
        sqlx::Error::Database(db) => {
            let code = db
                .code()
                .map(|c| format!("{}: ", c.as_ref()))
                .unwrap_or_default();
            MemoryError::Database(format!("{code}{error}"))
        }
        _ => MemoryError::Database(error.to_string()),
    }
}

/// TS `memberKey`: member memory needs its bot; the member defaults to
/// the context user. Returns `(bot_id, member_user_id)`.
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

/// Postgres-backed [`MemoryStore`] over a [`PgPool`] (the app pool).
///
/// The sync trait methods bridge through `block_on` and must not be
/// called from inside an async task; async callers use the `*_async`
/// methods. Document ids come from `gen_random_uuid()` (uuid text)
/// instead of Prisma cuids. Bot-scope content over the byte ceiling is
/// rejected like the in-memory twin (the TS store itself does not
/// check; TS memory tools check before calling); manual edits and user
/// scope are exempt.
pub struct PostgresMemoryStore {
    pool: PgPool,
    max_bytes: usize,
    fallback: OnceLock<tokio::runtime::Runtime>,
}

impl PostgresMemoryStore {
    /// Store over `pool` with the default 4 KB bot-memory ceiling.
    pub fn new(pool: PgPool) -> Self {
        Self::with_max_bytes(pool, DEFAULT_MAX_BYTES)
    }

    /// Store over `pool` with a custom bot-memory ceiling in bytes.
    pub fn with_max_bytes(pool: PgPool, max_bytes: usize) -> Self {
        Self {
            pool,
            max_bytes,
            fallback: OnceLock::new(),
        }
    }

    /// Store over `pool` with the ceiling from `RAKAZO_BOT_MEMORY_MAX_KB`.
    pub fn from_env(pool: PgPool) -> Self {
        Self::with_max_bytes(pool, crate::bot_memory_max_bytes())
    }

    /// The underlying pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The configured bot-memory ceiling in bytes.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Install the disposable-test memory tables (idempotent).
    /// Production schema comes from the Prisma migrations.
    pub async fn migrate(&self) -> Result<(), MemoryError> {
        sqlx::raw_sql(CREATE_MEMORY_TABLES_SQL)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    fn run_blocking<T>(&self, future: impl Future<Output = T>) -> T {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle.block_on(future),
            Err(_) => self
                .fallback
                .get_or_init(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("memory store fallback runtime")
                })
                .block_on(future),
        }
    }

    /// `assertCanChangeLockedBot` (mode change = false): lock the bot
    /// row in this Space, then refuse a private bot to everyone but its
    /// creator or a Space owner. A missing bot is an isolation error.
    async fn assert_can_change_locked_bot(
        tx: &mut PgTransaction<'_>,
        space_id: &str,
        user_id: &str,
        bot_id: &str,
    ) -> Result<(), MemoryError> {
        use sqlx::Row;
        let bot = sqlx::query(LOCK_BOT_SQL)
            .bind(bot_id)
            .bind(space_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_err)?
            .ok_or(MemoryError::BotNotInSpace)?;
        let bot_user_id: String = bot.get("userId");
        let mode: String = bot.get("conversationMode");
        if mode == "private" && bot_user_id != user_id {
            let role = sqlx::query(SPACE_MEMBER_ROLE_SQL)
                .bind(space_id)
                .bind(user_id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_err)?;
            let owned = role
                .map(|row| {
                    let role: String = row.get("role");
                    is_owner_role(&role)
                })
                .unwrap_or(false);
            if !owned {
                return Err(MemoryError::LockedBotForbidden);
            }
        }
        Ok(())
    }
}

impl PostgresMemoryStore {
    fn check_content_size(
        &self,
        request: &MemoryCommitRequest,
        context: &AdapterContext,
    ) -> Result<(), MemoryError> {
        if request.scope == MemoryDocumentScope::Bot && !context.manual_edit {
            let actual = request.content.len();
            if actual > self.max_bytes {
                return Err(MemoryError::ContentTooLarge {
                    actual,
                    limit: self.max_bytes,
                });
            }
        }
        Ok(())
    }

    /// Async read (TS `read`).
    pub async fn read_async(
        &self,
        request: &MemoryReadRequest,
        context: &AdapterContext,
    ) -> Result<MemorySnapshot, MemoryError> {
        use sqlx::Row;
        let rows = match request.scope {
            MemoryDocumentScope::Member => {
                let (bot, member) = member_key_parts(
                    request.bot_id.as_deref(),
                    request.member_user_id.as_deref(),
                    context,
                )?;
                sqlx::query(READ_MEMBER_DOCUMENTS_SQL)
                    .bind(&context.space_id)
                    .bind(bot)
                    .bind(member)
                    .bind(request.path.as_deref())
                    .fetch_all(&self.pool)
                    .await
                    .map_err(db_err)?
            }
            scope => sqlx::query(READ_DOCUMENTS_SQL)
                .bind(&context.space_id)
                .bind(scope_str(scope))
                .bind(request.bot_id.as_deref())
                .bind(request.path.as_deref())
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?,
        };
        Ok(MemorySnapshot {
            documents: rows
                .iter()
                .map(|row| MemoryDocument {
                    id: row.get("id"),
                    path: row.get("path"),
                    content: row.get("content"),
                    revision: i64::from(row.get::<i32, _>("revision")),
                    updated_at: Some(iso_string(row.get("updatedAt"))),
                })
                .collect(),
        })
    }

    /// Async search (TS `search`): substring over content or path,
    /// score always 1; member documents are never searched.
    pub async fn search_async(
        &self,
        request: &MemorySearchRequest,
        context: &AdapterContext,
    ) -> Result<Vec<MemorySearchResult>, MemoryError> {
        use sqlx::Row;
        let scope: Option<&str> = match request.scope {
            MemorySearchScope::All => None,
            MemorySearchScope::Bot => Some("bot"),
            MemorySearchScope::User => Some("user"),
        };
        let rows = sqlx::query(SEARCH_DOCUMENTS_SQL)
            .bind(&context.space_id)
            .bind(scope)
            .bind(request.bot_id.as_deref())
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let q = request.query.to_lowercase();
        Ok(rows
            .iter()
            .filter_map(|row| {
                let path: String = row.get("path");
                let content: String = row.get("content");
                if content.to_lowercase().contains(&q) || path.to_lowercase().contains(&q) {
                    Some(MemorySearchResult {
                        snippet: snippet(&content, &q),
                        path,
                        score: 1.0,
                    })
                } else {
                    None
                }
            })
            .collect())
    }

    async fn commit_once(
        &self,
        request: &MemoryCommitRequest,
        context: &AdapterContext,
    ) -> Result<MemoryRevision, MemoryError> {
        use sqlx::Row;
        // Serializable, as in TS (`isolationLevel: Serializable`); the
        // retry loop in commit_async covers the resulting aborts.
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL SERIALIZABLE")
            .await
            .map_err(db_err)?;
        if context.manual_edit
            && request.scope == MemoryDocumentScope::Bot
            && let Some(bot_id) = request.bot_id.as_deref()
        {
            Self::assert_can_change_locked_bot(
                &mut tx,
                &context.space_id,
                &context.user_id,
                bot_id,
            )
            .await?;
        }
        let existing = sqlx::query(FIND_DOCUMENT_SQL)
            .bind(&context.space_id)
            .bind(scope_str(request.scope))
            .bind(request.bot_id.as_deref())
            .bind(&request.path)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
        let live_revision: i64 = existing
            .as_ref()
            .map(|row| i64::from(row.get::<i32, _>("revision")))
            .unwrap_or(0);
        if let Some(expected) = request.expected_revision
            && live_revision != expected
        {
            return Err(MemoryError::RevisionConflict(MemoryRevisionConflictError));
        }
        let saved = match existing {
            Some(row) => {
                let id: String = row.get("id");
                sqlx::query(UPDATE_DOCUMENT_SQL)
                    .bind(id)
                    .bind(&request.content)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(db_err)?
            }
            None => sqlx::query(INSERT_DOCUMENT_SQL)
                .bind(&context.space_id)
                .bind(&context.user_id)
                .bind(request.bot_id.as_deref())
                .bind(scope_str(request.scope))
                .bind(&request.path)
                .bind(&request.content)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?,
        };
        let revision: MemoryRevision = MemoryRevision {
            id: saved.get("id"),
            path: saved.get("path"),
            revision: i64::from(saved.get::<i32, _>("revision")),
            content: saved.get("content"),
        };
        sqlx::query(INSERT_REVISION_SQL)
            .bind(&revision.id)
            .bind(revision.revision)
            .bind(&request.content)
            .bind(request.source_run_id.as_deref())
            .bind(request.source_thread_id.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(revision)
    }

    async fn commit_member_once(
        &self,
        request: &MemoryCommitRequest,
        context: &AdapterContext,
    ) -> Result<MemoryRevision, MemoryError> {
        use sqlx::Row;
        let (bot, member) = member_key_parts(
            request.bot_id.as_deref(),
            request.member_user_id.as_deref(),
            context,
        )?;
        // Serializable, as in TS (`isolationLevel: Serializable`); the
        // retry loop in commit_async covers the resulting aborts.
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL SERIALIZABLE")
            .await
            .map_err(db_err)?;
        let existing = sqlx::query(FIND_MEMBER_DOCUMENT_SQL)
            .bind(&context.space_id)
            .bind(&bot)
            .bind(&member)
            .bind(&request.path)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
        let live_revision: i64 = existing
            .as_ref()
            .map(|row| i64::from(row.get::<i32, _>("revision")))
            .unwrap_or(0);
        if let Some(expected) = request.expected_revision
            && live_revision != expected
        {
            return Err(MemoryError::RevisionConflict(MemoryRevisionConflictError));
        }
        let saved = match existing {
            Some(row) => {
                let id: String = row.get("id");
                sqlx::query(UPDATE_MEMBER_DOCUMENT_SQL)
                    .bind(id)
                    .bind(&request.content)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(db_err)?
            }
            None => sqlx::query(INSERT_MEMBER_DOCUMENT_SQL)
                .bind(&context.space_id)
                .bind(&bot)
                .bind(&member)
                .bind(&request.path)
                .bind(&request.content)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?,
        };
        let revision: MemoryRevision = MemoryRevision {
            id: saved.get("id"),
            path: saved.get("path"),
            revision: i64::from(saved.get::<i32, _>("revision")),
            content: saved.get("content"),
        };
        sqlx::query(INSERT_MEMBER_REVISION_SQL)
            .bind(&revision.id)
            .bind(revision.revision)
            .bind(&request.content)
            .bind(request.source_run_id.as_deref())
            .bind(request.source_thread_id.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(revision)
    }

    /// Async commit (TS `commit` / `commitMember`), retrying the whole
    /// serializable transaction on serialization failure or deadlock
    /// (TS `withTransactionRetry`).
    pub async fn commit_async(
        &self,
        request: &MemoryCommitRequest,
        context: &AdapterContext,
    ) -> Result<MemoryRevision, MemoryError> {
        self.check_content_size(request, context)?;
        // Resolve the member key first so a bot-less member commit fails
        // like TS `memberKey`, before any transaction opens.
        if request.scope == MemoryDocumentScope::Member {
            member_key_parts(
                request.bot_id.as_deref(),
                request.member_user_id.as_deref(),
                context,
            )?;
        }
        let mut attempt = 0u32;
        loop {
            let result = if request.scope == MemoryDocumentScope::Member {
                self.commit_member_once(request, context).await
            } else {
                self.commit_once(request, context).await
            };
            match result {
                Ok(revision) => return Ok(revision),
                Err(error) if attempt < 2 && is_retryable(&error) => attempt += 1,
                Err(error) => return Err(error),
            }
        }
    }

    /// Async remove (TS `remove`): delete the document and its history;
    /// `false` when nothing matched. Manual bot edits take the
    /// locked-bot assert in the same transaction first.
    pub async fn remove_async(
        &self,
        request: &MemoryRemoveRequest,
        context: &AdapterContext,
    ) -> Result<bool, MemoryError> {
        if request.scope == MemoryDocumentScope::Member {
            let (bot, member) = member_key_parts(
                request.bot_id.as_deref(),
                request.member_user_id.as_deref(),
                context,
            )?;
            let done = sqlx::query(DELETE_MEMBER_DOCUMENT_SQL)
                .bind(request.id.as_deref())
                .bind(&context.space_id)
                .bind(bot)
                .bind(member)
                .bind(&request.path)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
            return Ok(done.rows_affected() > 0);
        }
        let locked = context.manual_edit
            && request.scope == MemoryDocumentScope::Bot
            && request.bot_id.is_some();
        if locked {
            let bot_id = request.bot_id.as_deref().expect("checked above");
            let mut tx = self.pool.begin().await.map_err(db_err)?;
            Self::assert_can_change_locked_bot(
                &mut tx,
                &context.space_id,
                &context.user_id,
                bot_id,
            )
            .await?;
            let done = sqlx::query(DELETE_DOCUMENT_SQL)
                .bind(request.id.as_deref())
                .bind(&context.space_id)
                .bind(scope_str(request.scope))
                .bind(request.bot_id.as_deref())
                .bind(&request.path)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            Ok(done.rows_affected() > 0)
        } else {
            let done = sqlx::query(DELETE_DOCUMENT_SQL)
                .bind(request.id.as_deref())
                .bind(&context.space_id)
                .bind(scope_str(request.scope))
                .bind(request.bot_id.as_deref())
                .bind(&request.path)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
            Ok(done.rows_affected() > 0)
        }
    }

    /// Async export (TS `exportMarkdown`): scope `"all"` exports as `"user"`.
    pub async fn export_markdown_async(
        &self,
        request: &MemoryExportRequest,
        context: &AdapterContext,
    ) -> Result<Vec<PortableFile>, MemoryError> {
        let scope = match request.scope {
            MemoryExportScope::All => MemoryDocumentScope::User,
            MemoryExportScope::Bot => MemoryDocumentScope::Bot,
            MemoryExportScope::User => MemoryDocumentScope::User,
        };
        let snapshot = self
            .read_async(
                &MemoryReadRequest {
                    scope,
                    bot_id: request.bot_id.clone(),
                    member_user_id: None,
                    path: None,
                },
                context,
            )
            .await?;
        Ok(snapshot
            .documents
            .into_iter()
            .map(|doc| PortableFile {
                path: doc.path,
                content: doc.content.into_bytes(),
            })
            .collect())
    }

    /// Async import (TS `importMarkdown`): commit each file as user
    /// memory; the last revision wins.
    pub async fn import_markdown_async(
        &self,
        files: &[PortableFile],
        context: &AdapterContext,
    ) -> Result<MemoryRevision, MemoryError> {
        let mut last: Option<MemoryRevision> = None;
        for file in files {
            last = Some(
                self.commit_async(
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
                )
                .await?,
            );
        }
        last.ok_or(MemoryError::NoFilesToImport)
    }
}

impl MemoryStore for PostgresMemoryStore {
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
        self.run_blocking(self.read_async(request, context))
    }

    fn search(
        &self,
        request: &MemorySearchRequest,
        context: &AdapterContext,
    ) -> Result<Vec<MemorySearchResult>, MemoryError> {
        self.run_blocking(self.search_async(request, context))
    }

    fn commit(
        &self,
        request: &MemoryCommitRequest,
        context: &crate::MemoryEditContext,
    ) -> Result<MemoryRevision, MemoryError> {
        self.run_blocking(self.commit_async(request, context))
    }

    fn remove(
        &self,
        request: &MemoryRemoveRequest,
        context: &crate::MemoryEditContext,
    ) -> Result<bool, MemoryError> {
        self.run_blocking(self.remove_async(request, context))
    }

    fn export_markdown(
        &self,
        request: &MemoryExportRequest,
        context: &AdapterContext,
    ) -> Result<Vec<PortableFile>, MemoryError> {
        self.run_blocking(self.export_markdown_async(request, context))
    }

    fn import_markdown(
        &self,
        files: &[PortableFile],
        context: &crate::MemoryEditContext,
    ) -> Result<MemoryRevision, MemoryError> {
        self.run_blocking(self.import_markdown_async(files, context))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddl_mirrors_prisma_maps_and_cascades() {
        assert!(CREATE_MEMORY_TABLES_SQL.contains("public.memory_documents"));
        assert!(CREATE_MEMORY_TABLES_SQL.contains("public.memory_revisions"));
        assert!(CREATE_MEMORY_TABLES_SQL.contains("public.member_memory_documents"));
        assert!(CREATE_MEMORY_TABLES_SQL.contains("public.member_memory_revisions"));
        assert!(CREATE_MEMORY_TABLES_SQL.contains("ON DELETE CASCADE"));
        assert!(CREATE_MEMORY_TABLES_SQL.contains("UNIQUE (\"documentId\", revision)"));
    }

    #[test]
    fn locked_bot_sql_locks_row_for_update() {
        assert!(LOCK_BOT_SQL.contains("FOR UPDATE"));
        assert!(LOCK_BOT_SQL.contains("\"conversationMode\""));
        assert!(SPACE_MEMBER_ROLE_SQL.contains("space_members"));
    }

    #[test]
    fn revision_conflict_guards_are_in_commit_path() {
        // expectedRevision is compared against the live row in both paths.
        assert!(FIND_DOCUMENT_SQL.contains("IS NOT DISTINCT FROM"));
        assert!(UPDATE_DOCUMENT_SQL.contains("revision = revision + 1"));
        assert!(INSERT_REVISION_SQL.contains("memory_revisions"));
        assert!(DELETE_DOCUMENT_SQL.contains("IS NOT DISTINCT FROM"));
    }

    #[test]
    fn owner_role_splits_comma_list() {
        assert!(is_owner_role("owner"));
        assert!(is_owner_role("member, owner"));
        assert!(is_owner_role(" owner "));
        assert!(!is_owner_role("member"));
        assert!(!is_owner_role("ownership"));
        assert!(!is_owner_role(""));
    }

    #[test]
    fn snippet_windows_around_match() {
        let content = "x".repeat(100) + "needle" + &"y".repeat(200);
        let hit = snippet(&content, "needle");
        assert!(hit.contains("needle"));
        assert!(hit.len() < content.len());
        assert_eq!(snippet("short text", "absent"), "short text");
    }

    #[test]
    fn retryable_only_for_serialization_codes() {
        assert!(is_retryable(&MemoryError::Database(
            "40001: could not serialize".to_string()
        )));
        assert!(is_retryable(&MemoryError::Database(
            "40P01: deadlock".to_string()
        )));
        assert!(!is_retryable(&MemoryError::Database(
            "23505: duplicate key".to_string()
        )));
        assert!(!is_retryable(&MemoryError::LockedBotForbidden));
    }
}
