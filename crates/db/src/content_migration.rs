//! Content-encryption backfill (H1b).
//! TS source: ~/projects/rakazo/packages/db/src/encryption/content-migration.ts
//! (`migrateContent`: cursor scan by id, per-row locked rewrite, modes
//! encrypt/reencrypt/decrypt, safe to interrupt and rerun).
//!
//! Bounded to the hot tables with Rust writers/readers today —
//! `messages` (blocks/replyQuotes + search tokens), `events` (payload),
//! `tasks` (prompt). The remaining TS registry models (memory documents,
//! meeting/phone/calendar content, bot email, …) have no Rust PG
//! writers yet and join this migration when their stores land; their
//! rows stay plaintext-readable through the passthrough opens.

use rakazo_auth::content_crypto::{
    ContentLocation, ciphertext_key_id, is_ciphertext, json_key_ids, json_needs_sealing, seal_text,
};
use rakazo_auth::content_rows::{
    ContentKeyRing, message_search_tokens, open_json_located, open_prompt_text, seal_event_payload,
    seal_message_blocks, seal_reply_quotes,
};
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use sqlx::Row;

use crate::error::{DbError, Result};

/// TS `ContentMigrationMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentMigrationMode {
    /// Seal plaintext rows (the rollout migration).
    Encrypt,
    /// Also rewrite rows sealed under an older data-key version.
    Reencrypt,
    /// Write plaintext back (rollback to a release without encryption).
    Decrypt,
}

impl ContentMigrationMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "encrypt" => Some(Self::Encrypt),
            "reencrypt" => Some(Self::Reencrypt),
            "decrypt" => Some(Self::Decrypt),
            _ => None,
        }
    }
}

/// Per-table migration counters (TS `ContentMigrationProgress`).
#[derive(Clone, Debug, PartialEq)]
pub struct TableProgress {
    pub table: &'static str,
    pub scanned: u64,
    pub updated: u64,
}

fn location(table: &str, column: &str, row_id: &str, owner: &str) -> ContentLocation {
    ContentLocation {
        table: table.to_string(),
        column: column.to_string(),
        row_id: row_id.to_string(),
        owner: owner.to_string(),
    }
}

fn key_err(message: String) -> DbError {
    DbError::KeyError(message)
}

/// Walk messages/events/tasks by id in batches, rewriting rows that need
/// work under a per-row `FOR UPDATE` lock with a fresh read inside the
/// transaction (a concurrent application write is never overwritten with
/// stale content). Safe to interrupt and rerun: finished rows skip.
pub async fn migrate_content(
    pool: &PgPool,
    ring: &ContentKeyRing,
    mode: ContentMigrationMode,
    batch_size: i64,
) -> Result<Vec<TableProgress>> {
    let mut results = Vec::new();
    results.push(migrate_messages(pool, ring, mode, batch_size).await?);
    results.push(migrate_events(pool, ring, mode, batch_size).await?);
    results.push(migrate_tasks(pool, ring, mode, batch_size).await?);
    Ok(results)
}

async fn migrate_messages(
    pool: &PgPool,
    ring: &ContentKeyRing,
    mode: ContentMigrationMode,
    batch_size: i64,
) -> Result<TableProgress> {
    let mut progress = TableProgress {
        table: "messages",
        scanned: 0,
        updated: 0,
    };
    let mut cursor = String::new();
    loop {
        let rows = sqlx::query(
            r#"SELECT m.id, m.blocks, m."replyQuotes", cardinality(m."searchTokens") > 0 AS tokens,
                 t."spaceId" AS space_id, m."threadId" AS owner
               FROM messages m JOIN threads t ON t.id = m."threadId"
               WHERE m.id > $1 ORDER BY m.id LIMIT $2"#,
        )
        .bind(&cursor)
        .bind(batch_size)
        .fetch_all(pool)
        .await
        .map_err(DbError::from)?;
        if rows.is_empty() {
            break;
        }
        cursor = rows.last().map(|r| r.try_get::<String, _>("id").unwrap_or_default()).unwrap_or_default();
        progress.scanned += rows.len() as u64;
        let mut ids: Vec<String> = Vec::new();
        for row in &rows {
            let blocks: JsonValue = row.try_get("blocks").unwrap_or(JsonValue::Null);
            let quotes: Option<JsonValue> = row.try_get("replyQuotes").ok().flatten();
            let tokens: bool = row.try_get("tokens").unwrap_or(false);
            let space_id: String = row.try_get("space_id").unwrap_or_default();
            let needs = if mode == ContentMigrationMode::Decrypt {
                !json_key_ids(&blocks).is_empty()
                    || quotes.as_ref().is_some_and(|q| !json_key_ids(q).is_empty())
                    || tokens
            } else {
                let plaintext = json_needs_sealing(&blocks)
                    || quotes.as_ref().is_some_and(json_needs_sealing)
                    || !tokens;
                plaintext
                    || (mode == ContentMigrationMode::Reencrypt && {
                        let current = crate::space_keys::ensure_current_key(pool, ring, &space_id)
                            .await?
                            .map(|k| k.id);
                        let mut all_ids = json_key_ids(&blocks);
                        if let Some(q) = &quotes {
                            all_ids.extend(json_key_ids(q));
                        }
                        all_ids.iter().any(|id| Some(id.clone()) != current)
                    })
            };
            if needs {
                ids.push(row.try_get("id").unwrap_or_default());
            }
        }
        for id in &ids {
            if rewrite_message(pool, ring, mode, id).await? {
                progress.updated += 1;
            }
        }
        if (rows.len() as i64) < batch_size {
            break;
        }
    }
    Ok(progress)
}

async fn rewrite_message(
    pool: &PgPool,
    ring: &ContentKeyRing,
    mode: ContentMigrationMode,
    id: &str,
) -> Result<bool> {
    let mut tx = pool.begin().await.map_err(DbError::from)?;
    let row = sqlx::query(
        r#"SELECT m.blocks, m."replyQuotes", t."spaceId" AS space_id, m."threadId" AS owner
           FROM messages m JOIN threads t ON t.id = m."threadId"
           WHERE m.id = $1 FOR UPDATE OF m"#,
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(DbError::from)?;
    let Some(row) = row else {
        tx.rollback().await.map_err(DbError::from)?;
        return Ok(false);
    };
    let space_id: String = row.try_get("space_id").unwrap_or_default();
    let owner: String = row.try_get("owner").unwrap_or_default();
    let blocks: JsonValue = row.try_get("blocks").unwrap_or(JsonValue::Null);
    let quotes: Option<JsonValue> = row.try_get("replyQuotes").ok().flatten();
    if mode == ContentMigrationMode::Decrypt {
        let plain_blocks = open_json_located(
            ring,
            &location("messages", "blocks", id, &owner),
            &space_id,
            &blocks,
        )
        .map_err(|e| key_err(e.to_string()))?;
        let plain_quotes = match &quotes {
            Some(q) => Some(
                open_json_located(
                    ring,
                    &location("messages", "replyQuotes", id, &owner),
                    &space_id,
                    q,
                )
                .map_err(|e| key_err(e.to_string()))?,
            ),
            None => None,
        };
        // TS writes NULL tokens on decrypt; our exported column is
        // NOT NULL, so rollback writes the empty set (same no-match read).
        sqlx::query(
            r#"UPDATE messages SET blocks = $2, "replyQuotes" = $3, "searchTokens" = ARRAY[]::integer[] WHERE id = $1"#,
        )
        .bind(id)
        .bind(&plain_blocks)
        .bind(&plain_quotes)
        .execute(&mut *tx)
        .await
        .map_err(DbError::from)?;
    } else {
        let Some(key) = crate::space_keys::ensure_current_key(pool, ring, &space_id).await? else {
            tx.rollback().await.map_err(DbError::from)?;
            return Err(key_err(format!("no content key for space {space_id}")));
        };
        let plain_blocks = open_json_located(
            ring,
            &location("messages", "blocks", id, &owner),
            &space_id,
            &blocks,
        )
        .map_err(|e| key_err(e.to_string()))?;
        let plain_quotes = match &quotes {
            Some(q) => Some(
                open_json_located(
                    ring,
                    &location("messages", "replyQuotes", id, &owner),
                    &space_id,
                    q,
                )
                .map_err(|e| key_err(e.to_string()))?,
            ),
            None => None,
        };
        let sealed_blocks =
            seal_message_blocks(&key, &location("messages", "blocks", id, &owner), &plain_blocks);
        let sealed_quotes = plain_quotes
            .as_ref()
            .map(|q| seal_reply_quotes(&key, &location("messages", "replyQuotes", id, &owner), q));
        let tokens = message_search_tokens(&key, &plain_blocks, plain_quotes.as_ref());
        sqlx::query(
            r#"UPDATE messages SET blocks = $2, "replyQuotes" = $3, "searchTokens" = $4 WHERE id = $1"#,
        )
        .bind(id)
        .bind(&sealed_blocks)
        .bind(&sealed_quotes)
        .bind(&tokens)
        .execute(&mut *tx)
        .await
        .map_err(DbError::from)?;
    }
    tx.commit().await.map_err(DbError::from)?;
    Ok(true)
}

async fn migrate_events(
    pool: &PgPool,
    ring: &ContentKeyRing,
    mode: ContentMigrationMode,
    batch_size: i64,
) -> Result<TableProgress> {
    let mut progress = TableProgress {
        table: "events",
        scanned: 0,
        updated: 0,
    };
    let mut cursor = String::new();
    loop {
        let rows = sqlx::query(
            r#"SELECT id, payload, "spaceId" AS space_id, "threadId" AS owner
               FROM events WHERE id > $1 ORDER BY id LIMIT $2"#,
        )
        .bind(&cursor)
        .bind(batch_size)
        .fetch_all(pool)
        .await
        .map_err(DbError::from)?;
        if rows.is_empty() {
            break;
        }
        cursor = rows.last().map(|r| r.try_get::<String, _>("id").unwrap_or_default()).unwrap_or_default();
        progress.scanned += rows.len() as u64;
        let mut ids: Vec<String> = Vec::new();
        for row in &rows {
            let payload: JsonValue = row.try_get("payload").unwrap_or(JsonValue::Null);
            let space_id: String = row.try_get("space_id").unwrap_or_default();
            let needs = if mode == ContentMigrationMode::Decrypt {
                !json_key_ids(&payload).is_empty()
            } else {
                json_needs_sealing(&payload)
                    || (mode == ContentMigrationMode::Reencrypt && {
                        let current = crate::space_keys::ensure_current_key(pool, ring, &space_id)
                            .await?
                            .map(|k| k.id);
                        json_key_ids(&payload)
                            .iter()
                            .any(|id| Some(id.clone()) != current)
                    })
            };
            if needs {
                ids.push(row.try_get("id").unwrap_or_default());
            }
        }
        for id in &ids {
            if rewrite_event(pool, ring, mode, id).await? {
                progress.updated += 1;
            }
        }
        if (rows.len() as i64) < batch_size {
            break;
        }
    }
    Ok(progress)
}

async fn rewrite_event(
    pool: &PgPool,
    ring: &ContentKeyRing,
    mode: ContentMigrationMode,
    id: &str,
) -> Result<bool> {
    let mut tx = pool.begin().await.map_err(DbError::from)?;
    let row = sqlx::query(
        r#"SELECT payload, "spaceId" AS space_id, "threadId" AS owner
           FROM events WHERE id = $1 FOR UPDATE"#,
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(DbError::from)?;
    let Some(row) = row else {
        tx.rollback().await.map_err(DbError::from)?;
        return Ok(false);
    };
    let space_id: String = row.try_get("space_id").unwrap_or_default();
    let owner: String = row.try_get("owner").unwrap_or_default();
    let payload: JsonValue = row.try_get("payload").unwrap_or(JsonValue::Null);
    let loc = location("events", "payload", id, &owner);
    let written = if mode == ContentMigrationMode::Decrypt {
        open_json_located(ring, &loc, &space_id, &payload).map_err(|e| key_err(e.to_string()))?
    } else {
        let Some(key) = crate::space_keys::ensure_current_key(pool, ring, &space_id).await? else {
            tx.rollback().await.map_err(DbError::from)?;
            return Err(key_err(format!("no content key for space {space_id}")));
        };
        let plain = open_json_located(ring, &loc, &space_id, &payload)
            .map_err(|e| key_err(e.to_string()))?;
        seal_event_payload(&key, &loc, &plain)
    };
    sqlx::query("UPDATE events SET payload = $2 WHERE id = $1")
        .bind(id)
        .bind(&written)
        .execute(&mut *tx)
        .await
        .map_err(DbError::from)?;
    tx.commit().await.map_err(DbError::from)?;
    Ok(true)
}

async fn migrate_tasks(
    pool: &PgPool,
    ring: &ContentKeyRing,
    mode: ContentMigrationMode,
    batch_size: i64,
) -> Result<TableProgress> {
    let mut progress = TableProgress {
        table: "tasks",
        scanned: 0,
        updated: 0,
    };
    let mut cursor = String::new();
    loop {
        let rows = sqlx::query(
            r#"SELECT id, prompt, "spaceId" AS space_id, "threadId" AS owner
               FROM tasks WHERE id > $1 ORDER BY id LIMIT $2"#,
        )
        .bind(&cursor)
        .bind(batch_size)
        .fetch_all(pool)
        .await
        .map_err(DbError::from)?;
        if rows.is_empty() {
            break;
        }
        cursor = rows.last().map(|r| r.try_get::<String, _>("id").unwrap_or_default()).unwrap_or_default();
        progress.scanned += rows.len() as u64;
        let mut ids: Vec<String> = Vec::new();
        for row in &rows {
            let prompt: String = row.try_get("prompt").unwrap_or_default();
            let space_id: String = row.try_get("space_id").unwrap_or_default();
            let needs = if mode == ContentMigrationMode::Decrypt {
                is_ciphertext(&prompt)
            } else if !is_ciphertext(&prompt) {
                true
            } else if mode == ContentMigrationMode::Reencrypt {
                let current = crate::space_keys::ensure_current_key(pool, ring, &space_id)
                    .await?
                    .map(|k| k.id);
                ciphertext_key_id(&prompt).map(str::to_owned) != current
            } else {
                false
            };
            if needs {
                ids.push(row.try_get("id").unwrap_or_default());
            }
        }
        for id in &ids {
            if rewrite_task(pool, ring, mode, id).await? {
                progress.updated += 1;
            }
        }
        if (rows.len() as i64) < batch_size {
            break;
        }
    }
    Ok(progress)
}

async fn rewrite_task(
    pool: &PgPool,
    ring: &ContentKeyRing,
    mode: ContentMigrationMode,
    id: &str,
) -> Result<bool> {
    let mut tx = pool.begin().await.map_err(DbError::from)?;
    let row = sqlx::query(
        r#"SELECT prompt, "spaceId" AS space_id, "threadId" AS owner
           FROM tasks WHERE id = $1 FOR UPDATE"#,
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(DbError::from)?;
    let Some(row) = row else {
        tx.rollback().await.map_err(DbError::from)?;
        return Ok(false);
    };
    let space_id: String = row.try_get("space_id").unwrap_or_default();
    let owner: String = row.try_get("owner").unwrap_or_default();
    let prompt: String = row.try_get("prompt").unwrap_or_default();
    let loc = location("tasks", "prompt", id, &owner);
    let written = if mode == ContentMigrationMode::Decrypt {
        open_prompt_text(ring, &loc, &space_id, &prompt).map_err(|e| key_err(e.to_string()))?
    } else {
        let Some(key) = crate::space_keys::ensure_current_key(pool, ring, &space_id).await? else {
            tx.rollback().await.map_err(DbError::from)?;
            return Err(key_err(format!("no content key for space {space_id}")));
        };
        let plain = open_prompt_text(ring, &loc, &space_id, &prompt)
            .map_err(|e| key_err(e.to_string()))?;
        seal_text(&key, &loc, &plain)
    };
    sqlx::query("UPDATE tasks SET prompt = $2 WHERE id = $1")
        .bind(id)
        .bind(&written)
        .execute(&mut *tx)
        .await
        .map_err(DbError::from)?;
    tx.commit().await.map_err(DbError::from)?;
    Ok(true)
}
