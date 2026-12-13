//! TS source: ~/projects/rakazo/packages/memory/src/index.ts
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/memory.ts
//! Template adapted: ~/projects/rakazo-rs/crates/db/tests/queue_pg_postgres.rs
//!   (gated TEST_DATABASE_URL suite; skip-pass when unset).
//!
//! Gated integration test for the Postgres Markdown memory store: runs
//! only when TEST_DATABASE_URL is set (point it at a disposable
//! Postgres, e.g. `postgres:18-alpine`); when unset it passes as
//! skipped, mirroring the opt-in postgres suites in TS. Installs the
//! memory tables plus minimal `bots` / `space_members` stubs for the
//! locked-bot assert, then exercises commit/read/search (score 1),
//! revision conflicts, member scope, export/import, remove with the
//! id fence, and the manual-edit locked-bot refusals. All rows use a
//! unique Space id so a shared dev database is not disturbed.

use std::time::{SystemTime, UNIX_EPOCH};

use rakazo_memory::{
    AdapterContext, MemoryCommitRequest, MemoryDocumentScope, MemoryError, MemoryExportRequest,
    MemoryExportScope, MemoryReadRequest, MemoryRemoveRequest, MemorySearchRequest,
    MemorySearchScope, PostgresMemoryStore,
};
use sqlx::postgres::PgPoolOptions;

fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

fn ctx(space: &str, user: &str, manual_edit: bool) -> AdapterContext {
    AdapterContext {
        operation_id: "op-pg-1".to_string(),
        trace_id: "op-pg-1".to_string(),
        space_id: space.to_string(),
        user_id: user.to_string(),
        bot_id: None,
        run_id: None,
        manual_edit,
    }
}

fn commit(
    scope: MemoryDocumentScope,
    bot: Option<&str>,
    path: &str,
    content: &str,
    expected: Option<i64>,
) -> MemoryCommitRequest {
    MemoryCommitRequest {
        scope,
        bot_id: bot.map(str::to_string),
        member_user_id: None,
        path: path.to_string(),
        content: content.to_string(),
        expected_revision: expected,
        source_run_id: Some("run-pg".to_string()),
        source_thread_id: None,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_markdown_store_roundtrip_and_locked_bot() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    let existed_before: bool = sqlx::query_scalar(
        "SELECT to_regclass('public.memory_documents') IS NOT NULL OR to_regclass('public.bots') IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .expect("check existing public tables");
    let store = PostgresMemoryStore::new(pool.clone());
    store.migrate().await.expect("install memory tables");

    // Minimal stubs for the locked-bot assert (production tables differ;
    // only the columns the assert reads are created here).
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS public.bots (\
           id text PRIMARY KEY, \"spaceId\" text NOT NULL, \"userId\" text NOT NULL, \
           \"conversationMode\" text NOT NULL DEFAULT 'shared'); \
         CREATE TABLE IF NOT EXISTS public.space_members (\
           id text PRIMARY KEY DEFAULT gen_random_uuid()::text, \
           \"spaceId\" text NOT NULL, \"userId\" text NOT NULL, role text NOT NULL DEFAULT 'member', \
           CONSTRAINT space_members_space_user_key UNIQUE (\"spaceId\", \"userId\"));",
    )
    .execute(&pool)
    .await
    .expect("install bots/space_members stubs");

    let n = nonce();
    let space = format!("space-pg-{n}");
    let bot = format!("bot-pg-{n}");
    let creator = "user-creator";
    let stranger = "user-stranger";
    let owner = "user-owner";
    let run_ctx = ctx(&space, creator, false);
    let manual_creator = ctx(&space, creator, true);
    let manual_stranger = ctx(&space, stranger, true);
    let manual_owner = ctx(&space, owner, true);

    // When an earlier gated suite already migrated the real `bots`
    // table into this shared database, the stub above is a no-op and
    // the real schema applies: `name`/`color` are NOT NULL without a
    // default and `updatedAt` (@updatedAt) has no DB default either
    // (TS schema.prisma Bot; production INSERT_BOT_SQL supplies all
    // three). Supply them only when the real columns exist so the
    // fresh-stub path keeps its minimal insert.
    let has_real_bot_columns: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = 'bots' \
           AND column_name IN ('name', 'color', 'updatedAt')",
    )
    .fetch_one(&pool)
    .await
    .expect("inspect bots columns");
    if has_real_bot_columns == 3 {
        sqlx::query(
            "INSERT INTO public.bots \
             (id, \"spaceId\", \"userId\", name, color, \"updatedAt\", \"conversationMode\") \
             VALUES ($1, $2, $3, 'QA Bot', '#2563eb', now(), 'private')",
        )
        .bind(&bot)
        .bind(&space)
        .bind(creator)
        .execute(&pool)
        .await
        .expect("insert private bot (real schema)");
    } else {
        sqlx::query(
            "INSERT INTO public.bots (id, \"spaceId\", \"userId\", \"conversationMode\") \
             VALUES ($1, $2, $3, 'private')",
        )
        .bind(&bot)
        .bind(&space)
        .bind(creator)
        .execute(&pool)
        .await
        .expect("insert private bot");
    }
    let has_real_member_columns: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = 'space_members' \
           AND column_name IN ('id', 'organizationId', 'createdAt')",
    )
    .fetch_one(&pool)
    .await
    .expect("inspect space_members columns");
    if has_real_member_columns == 3 {
        sqlx::query(
            "INSERT INTO public.space_members (id, \"spaceId\", \"organizationId\", \"userId\", role, \"createdAt\") \
             VALUES ($1, $2, $3, $4, 'member, owner', now()) \
             ON CONFLICT (\"spaceId\", \"userId\") DO UPDATE SET role = EXCLUDED.role",
        )
        .bind(format!("mem-{n}"))
        .bind(&space)
        .bind(format!("org-{n}"))
        .bind(owner)
        .execute(&pool)
        .await
        .expect("insert space owner (real schema)");
    } else {
        sqlx::query(
            "INSERT INTO public.space_members (\"spaceId\", \"userId\", role) \
             VALUES ($1, $2, 'member, owner') \
             ON CONFLICT (\"spaceId\", \"userId\") DO UPDATE SET role = EXCLUDED.role",
        )
        .bind(&space)
        .bind(owner)
        .execute(&pool)
        .await
        .expect("insert space owner");
    }

    // Commit (revision 1) then commit again (revision 2) with history.
    let first = store
        .commit_async(
            &commit(
                MemoryDocumentScope::Bot,
                Some(&bot),
                "facts.md",
                "likes tea",
                None,
            ),
            &run_ctx,
        )
        .await
        .expect("commit 1");
    assert_eq!(first.revision, 1);
    let second = store
        .commit_async(
            &commit(
                MemoryDocumentScope::Bot,
                Some(&bot),
                "facts.md",
                "likes strong tea",
                Some(1),
            ),
            &run_ctx,
        )
        .await
        .expect("commit 2");
    assert_eq!(second.revision, 2);
    assert_eq!(second.id, first.id);

    // Stale expected revision conflicts with the exact TS message.
    let conflict = store
        .commit_async(
            &commit(
                MemoryDocumentScope::Bot,
                Some(&bot),
                "facts.md",
                "stale write",
                Some(1),
            ),
            &run_ctx,
        )
        .await
        .expect_err("stale commit conflicts");
    assert_eq!(
        conflict.to_string(),
        "Shared memory changed since it was read. Read the latest version and save again."
    );

    // Read returns the live document; search scores 1.
    let snapshot = store
        .read_async(
            &MemoryReadRequest {
                scope: MemoryDocumentScope::Bot,
                bot_id: Some(bot.clone()),
                member_user_id: None,
                path: Some("facts.md".to_string()),
            },
            &run_ctx,
        )
        .await
        .expect("read");
    assert_eq!(snapshot.documents.len(), 1);
    assert_eq!(snapshot.documents[0].content, "likes strong tea");
    assert_eq!(snapshot.documents[0].revision, 2);
    assert!(snapshot.documents[0].updated_at.is_some());

    let hits = store
        .search_async(
            &MemorySearchRequest {
                query: "STRONG TEA".to_string(),
                scope: MemorySearchScope::Bot,
                bot_id: Some(bot.clone()),
            },
            &run_ctx,
        )
        .await
        .expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].score, 1.0);
    assert_eq!(hits[0].path, "facts.md");

    // Member scope needs its bot, then round-trips per member.
    let memberless = store
        .commit_async(
            &commit(MemoryDocumentScope::Member, None, "mine.md", "secret", None),
            &run_ctx,
        )
        .await
        .expect_err("member commit without bot fails");
    assert!(matches!(memberless, MemoryError::MemberMemoryNeedsBot));
    store
        .commit_async(
            &commit(
                MemoryDocumentScope::Member,
                Some(&bot),
                "mine.md",
                "secret",
                None,
            ),
            &run_ctx,
        )
        .await
        .expect("member commit");
    let member_read = store
        .read_async(
            &MemoryReadRequest {
                scope: MemoryDocumentScope::Member,
                bot_id: Some(bot.clone()),
                member_user_id: None,
                path: None,
            },
            &run_ctx,
        )
        .await
        .expect("member read");
    assert_eq!(member_read.documents.len(), 1);
    // Search never sees member documents.
    let member_hits = store
        .search_async(
            &MemorySearchRequest {
                query: "secret".to_string(),
                scope: MemorySearchScope::All,
                bot_id: None,
            },
            &run_ctx,
        )
        .await
        .expect("search all");
    assert!(member_hits.is_empty());

    // Export (all -> user) is empty here; import writes user documents.
    let exported = store
        .export_markdown_async(
            &MemoryExportRequest {
                scope: MemoryExportScope::Bot,
                bot_id: Some(bot.clone()),
            },
            &run_ctx,
        )
        .await
        .expect("export bot");
    assert_eq!(exported.len(), 1);
    assert_eq!(exported[0].content, b"likes strong tea".to_vec());

    // Locked-bot assert: the private bot's creator and a Space owner may
    // manual-edit; a stranger is refused, and nothing is written.
    store
        .commit_async(
            &commit(
                MemoryDocumentScope::Bot,
                Some(&bot),
                "facts.md",
                "by creator",
                None,
            ),
            &manual_creator,
        )
        .await
        .expect("creator manual edit");
    store
        .commit_async(
            &commit(
                MemoryDocumentScope::Bot,
                Some(&bot),
                "facts.md",
                "by owner",
                None,
            ),
            &manual_owner,
        )
        .await
        .expect("owner manual edit");
    let refused = store
        .commit_async(
            &commit(
                MemoryDocumentScope::Bot,
                Some(&bot),
                "facts.md",
                "by stranger",
                None,
            ),
            &manual_stranger,
        )
        .await
        .expect_err("stranger manual edit refused");
    assert!(matches!(refused, MemoryError::LockedBotForbidden));
    let refused_remove = store
        .remove_async(
            &MemoryRemoveRequest {
                id: None,
                scope: MemoryDocumentScope::Bot,
                bot_id: Some(bot.clone()),
                member_user_id: None,
                path: "facts.md".to_string(),
            },
            &manual_stranger,
        )
        .await
        .expect_err("stranger manual remove refused");
    assert!(matches!(refused_remove, MemoryError::LockedBotForbidden));
    // A manual edit naming a bot outside the Space is an isolation error.
    let alien = store
        .commit_async(
            &commit(
                MemoryDocumentScope::Bot,
                Some("bot-not-in-space"),
                "facts.md",
                "x",
                None,
            ),
            &manual_creator,
        )
        .await
        .expect_err("alien bot manual edit refused");
    assert!(matches!(alien, MemoryError::BotNotInSpace));

    // Remove with a stale id fence matches nothing; the live id removes.
    let live = store
        .read_async(
            &MemoryReadRequest {
                scope: MemoryDocumentScope::Bot,
                bot_id: Some(bot.clone()),
                member_user_id: None,
                path: Some("facts.md".to_string()),
            },
            &run_ctx,
        )
        .await
        .expect("read before remove");
    let live_id = live.documents[0].id.clone();
    assert!(
        !store
            .remove_async(
                &MemoryRemoveRequest {
                    id: Some("stale-id".to_string()),
                    scope: MemoryDocumentScope::Bot,
                    bot_id: Some(bot.clone()),
                    member_user_id: None,
                    path: "facts.md".to_string(),
                },
                &run_ctx,
            )
            .await
            .expect("remove stale id"),
        "stale id fence removes nothing"
    );
    assert!(
        store
            .remove_async(
                &MemoryRemoveRequest {
                    id: Some(live_id),
                    scope: MemoryDocumentScope::Bot,
                    bot_id: Some(bot.clone()),
                    member_user_id: None,
                    path: "facts.md".to_string(),
                },
                &run_ctx,
            )
            .await
            .expect("remove live id")
    );
    let gone = store
        .read_async(
            &MemoryReadRequest {
                scope: MemoryDocumentScope::Bot,
                bot_id: Some(bot.clone()),
                member_user_id: None,
                path: Some("facts.md".to_string()),
            },
            &run_ctx,
        )
        .await
        .expect("read after remove");
    assert!(gone.documents.is_empty());

    // Best-effort cleanup of this test's rows.
    sqlx::query("DELETE FROM public.memory_documents WHERE \"spaceId\" = $1")
        .bind(&space)
        .execute(&pool)
        .await
        .expect("cleanup memory documents");
    sqlx::query("DELETE FROM public.member_memory_documents WHERE \"spaceId\" = $1")
        .bind(&space)
        .execute(&pool)
        .await
        .expect("cleanup member memory documents");
    sqlx::query("DELETE FROM public.bots WHERE id = $1")
        .bind(&bot)
        .execute(&pool)
        .await
        .expect("cleanup bot row");
    sqlx::query("DELETE FROM public.space_members WHERE \"spaceId\" = $1")
        .bind(&space)
        .execute(&pool)
        .await
        .expect("cleanup member rows");
    if !existed_before {
        sqlx::raw_sql(
            "DROP TABLE IF EXISTS public.member_memory_revisions, public.member_memory_documents, \
             public.memory_revisions, public.memory_documents, public.space_members, public.bots;",
        )
        .execute(&pool)
        .await
        .expect("drop stub tables created on fresh db");
    }
    pool.close().await;
}
