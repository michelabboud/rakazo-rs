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

use std::collections::HashSet;

use rakazo_auth::content_crypto::{
    ContentLocation, SEALED_FIELD, ciphertext_key_id, is_ciphertext,
    json_key_ids, json_needs_sealing, seal_text,
};
use rakazo_auth::content_rows::{
    ContentKeyRing, message_search_tokens, seal_event_payload, seal_message_blocks,
    seal_reply_quotes,
};
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use sqlx::postgres::PgRow;

use crate::content_read::{ContentSource, open_json, open_text};
use crate::error::{DbError, Result};
use crate::pg_row::column;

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

fn scan_error(table: &'static str, operation: &'static str) -> DbError {
    DbError::ContentMigrationScan { table, operation }
}

fn row_error(table: &'static str, id: &str, field: &'static str) -> DbError {
    DbError::ContentMigrationRow {
        table,
        row_id: id.to_owned(),
        field,
    }
}

struct ContentRow {
    table: &'static str,
    id: String,
    space_id: String,
    owner: String,
}

impl ContentRow {
    fn decode_scan(row: &PgRow, table: &'static str) -> Result<Self> {
        let label: Option<&str> =
            column(row, "row_label").map_err(|_| scan_error(table, "decode row id"))?;
        let id =
            column(row, "id").map_err(|_| row_error(table, label.unwrap_or("<null>"), "id"))?;
        Self::decode(row, table, id)
    }

    fn decode(row: &PgRow, table: &'static str, id: String) -> Result<Self> {
        // A message takes its space from its thread. One whose thread is gone has no key
        // to use, so an operator must delete it or restore the thread before resuming.
        let space_field = if table == "messages" { "its thread or the thread's spaceId is missing" } else { "spaceId" };
        let space_id = column(row, "space_id").map_err(|_| row_error(table, &id, space_field))?;
        let owner = column(row, "owner").map_err(|_| row_error(table, &id, "threadId"))?;
        Ok(Self {
            table,
            id,
            space_id,
            owner,
        })
    }

    fn location(&self, field: &str) -> ContentLocation {
        location(self.table, field, &self.id, &self.owner)
    }

    fn error(&self, field: &'static str) -> DbError {
        row_error(self.table, &self.id, field)
    }

    fn get<'r, T: sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>>(
        &self,
        row: &'r PgRow,
        field: &'static str,
    ) -> Result<T> {
        column(row, field).map_err(|_| self.error(field))
    }

    async fn current_key(
        &self,
        pool: &PgPool,
        ring: &ContentKeyRing,
        loaded: &mut HashSet<String>,
    ) -> Result<rakazo_auth::content_crypto::DataKey> {
        // Opening a row may have cached only its old key.
        if loaded.insert(self.space_id.clone()) {
            crate::space_keys::load_space_keys(pool, ring, &self.space_id)
                .await
                .map_err(|_| self.error("space key"))?;
        }
        crate::space_keys::ensure_current_key(pool, ring, &self.space_id)
            .await
            .map_err(|_| self.error("space key"))?
            .ok_or_else(|| self.error("space key"))
    }

    fn check_space(&self, key: &rakazo_auth::content_crypto::DataKey) -> Result<()> {
        if self.space_id != key.space_id {
            return Err(self.error("spaceId changed during migration"));
        }
        Ok(())
    }
}

async fn open_sealed_json(
    pool: &PgPool,
    ring: &ContentKeyRing,
    row: &ContentRow,
    field: &'static str,
    value: &JsonValue,
) -> Result<Option<JsonValue>> {
    let has_envelope = |item: &JsonValue| item.get(SEALED_FIELD).is_some();
    if value.as_array().map_or_else(
        || has_envelope(value),
        |items| items.iter().any(has_envelope),
    ) {
        return open_json(
            ContentSource::Pool(pool),
            Some(ring),
            &row.space_id,
            &row.location(field),
            value.clone(),
        )
        .await
        .map(Some)
        .map_err(|_| row.error(field));
    }
    Ok(None)
}

fn check_message_shape(
    row: &ContentRow,
    blocks: &JsonValue,
    quotes: Option<&JsonValue>,
) -> Result<()> {
    if !blocks.is_array() {
        return Err(row.error("blocks"));
    }
    if quotes.is_some_and(|value| !value.is_array() && !value.is_null()) {
        return Err(row.error("replyQuotes"));
    }
    Ok(())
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
    if batch_size <= 0 {
        return Err(DbError::ContentMigrationScan {
            table: "content tables",
            operation: "invalid batch size",
        });
    }
    let mut loaded = HashSet::new();
    Ok(vec![
        migrate_messages(pool, ring, mode, batch_size, &mut loaded).await?,
        migrate_events(pool, ring, mode, batch_size, &mut loaded).await?,
        migrate_tasks(pool, ring, mode, batch_size, &mut loaded).await?,
    ])
}

async fn migrate_messages(
    pool: &PgPool,
    ring: &ContentKeyRing,
    mode: ContentMigrationMode,
    batch_size: i64,
    loaded: &mut HashSet<String>,
) -> Result<TableProgress> {
    let mut progress = TableProgress {
        table: "messages",
        scanned: 0,
        updated: 0,
    };
    let mut cursor: Option<String> = None;
    loop {
        let rows = sqlx::query(
            r#"SELECT m.id, m.id::text AS row_label, m.blocks, m."replyQuotes", m."searchTokens",
                 t."spaceId" AS space_id, m."threadId" AS owner
               FROM messages m LEFT JOIN threads t ON t.id = m."threadId"
               WHERE ($1::text IS NULL OR m.id > $1) ORDER BY m.id LIMIT $2"#,
        )
        .bind(&cursor)
        .bind(batch_size)
        .fetch_all(pool)
        .await
        .map_err(|_| scan_error(progress.table, "read batch"))?;
        for row in &rows {
            let meta = ContentRow::decode_scan(row, progress.table)?;
            let blocks: JsonValue = meta.get(row, "blocks")?;
            let quotes: Option<JsonValue> = meta.get(row, "replyQuotes")?;
            let tokens = meta
                .get::<Option<Vec<i32>>>(row, "searchTokens")?
                .is_some_and(|v| !v.is_empty());
            let opened_blocks = open_sealed_json(pool, ring, &meta, "blocks", &blocks).await?;
            let opened_quotes = match &quotes {
                Some(quotes) => open_sealed_json(pool, ring, &meta, "replyQuotes", quotes).await?,
                None => None,
            };
            let plain_blocks = opened_blocks.as_ref().unwrap_or(&blocks);
            let plain_quotes = opened_quotes.as_ref().or(quotes.as_ref());
            check_message_shape(&meta, plain_blocks, plain_quotes)?;
            let mut ids = json_key_ids(&blocks);
            if let Some(quotes) = &quotes {
                ids.extend(json_key_ids(quotes));
            }
            let needs = match mode {
                ContentMigrationMode::Decrypt => !ids.is_empty() || tokens,
                ContentMigrationMode::Encrypt | ContentMigrationMode::Reencrypt => {
                    json_needs_sealing(&blocks)
                        || quotes.as_ref().is_some_and(json_needs_sealing)
                        || (!ids.is_empty()
                            && (!tokens || mode == ContentMigrationMode::Reencrypt)
                            && {
                                let key = meta.current_key(pool, ring, loaded).await?;
                                (mode == ContentMigrationMode::Reencrypt
                                    && ids.iter().any(|id| id != &key.id))
                                    || (!tokens
                                        && !message_search_tokens(&key, plain_blocks, plain_quotes)
                                            .is_empty())
                            })
                }
            };
            if needs {
                let key = if mode == ContentMigrationMode::Decrypt {
                    None
                } else {
                    Some(meta.current_key(pool, ring, loaded).await?)
                };
                if rewrite_message(pool, ring, &meta, key.as_ref()).await? {
                    progress.updated += 1;
                }
            }
            progress.scanned += 1;
            cursor = Some(meta.id);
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
    original: &ContentRow,
    key: Option<&rakazo_auth::content_crypto::DataKey>,
) -> Result<bool> {
    let id = original.id.as_str();
    let mut tx = pool.begin().await.map_err(|_| original.error("begin"))?;
    let row = sqlx::query(
        r#"SELECT m.blocks, m."replyQuotes", m."searchTokens", t."spaceId" AS space_id, m."threadId" AS owner
           FROM messages m LEFT JOIN threads t ON t.id = m."threadId"
           WHERE m.id = $1 FOR UPDATE OF m"#,
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| original.error("read locked row"))?;
    let Some(row) = row else {
        tx.rollback()
            .await
            .map_err(|_| original.error("rollback"))?;
        return Ok(false);
    };
    let meta = ContentRow::decode(&row, original.table, original.id.clone())?;
    if let Some(key) = key {
        meta.check_space(key)?;
    }
    let blocks: JsonValue = meta.get(&row, "blocks")?;
    let quotes: Option<JsonValue> = meta.get(&row, "replyQuotes")?;
    let _: Option<Vec<i32>> = meta.get(&row, "searchTokens")?;

    let plain_blocks = open_json(
        ContentSource::Transaction(&mut tx),
        Some(ring),
        &meta.space_id,
        &meta.location("blocks"),
        blocks,
    )
    .await
    .map_err(|_| meta.error("blocks"))?;
    let plain_quotes = match quotes {
        Some(quotes) => Some(
            open_json(
                ContentSource::Transaction(&mut tx),
                Some(ring),
                &meta.space_id,
                &meta.location("replyQuotes"),
                quotes,
            )
            .await
            .map_err(|_| meta.error("replyQuotes"))?,
        ),
        None => None,
    };
    check_message_shape(&meta, &plain_blocks, plain_quotes.as_ref())?;
    if let Some(key) = key {
        let sealed_blocks = seal_message_blocks(key, &meta.location("blocks"), &plain_blocks);
        let sealed_quotes = plain_quotes
            .as_ref()
            .map(|q| seal_reply_quotes(key, &meta.location("replyQuotes"), q));
        let tokens = message_search_tokens(key, &plain_blocks, plain_quotes.as_ref());
        sqlx::query(
            r#"UPDATE messages SET blocks = $2, "replyQuotes" = $3, "searchTokens" = $4 WHERE id = $1"#,
        )
        .bind(id)
        .bind(&sealed_blocks)
        .bind(&sealed_quotes)
        .bind(&tokens)
        .execute(&mut *tx)
        .await
        .map_err(|_| meta.error("write"))?;
    } else {
        // Both an empty array and Prisma's nullable array have no search matches.
        sqlx::query(
            r#"UPDATE messages SET blocks = $2, "replyQuotes" = $3, "searchTokens" = ARRAY[]::integer[] WHERE id = $1"#,
        )
        .bind(id)
        .bind(&plain_blocks)
        .bind(&plain_quotes)
        .execute(&mut *tx)
        .await
        .map_err(|_| meta.error("write"))?;
    }
    tx.commit().await.map_err(|_| meta.error("commit"))?;
    Ok(true)
}

async fn migrate_events(
    pool: &PgPool,
    ring: &ContentKeyRing,
    mode: ContentMigrationMode,
    batch_size: i64,
    loaded: &mut HashSet<String>,
) -> Result<TableProgress> {
    let mut progress = TableProgress {
        table: "events",
        scanned: 0,
        updated: 0,
    };
    let mut cursor: Option<String> = None;
    loop {
        let rows = sqlx::query(
            r#"SELECT id, id::text AS row_label, payload, "spaceId" AS space_id, "threadId" AS owner
               FROM events WHERE ($1::text IS NULL OR id > $1) ORDER BY id LIMIT $2"#,
        )
        .bind(&cursor)
        .bind(batch_size)
        .fetch_all(pool)
        .await
        .map_err(|_| scan_error(progress.table, "read batch"))?;
        for row in &rows {
            let meta = ContentRow::decode_scan(row, progress.table)?;
            let payload: JsonValue = meta.get(row, "payload")?;
            open_sealed_json(pool, ring, &meta, "payload", &payload).await?;
            let ids = json_key_ids(&payload);
            let needs = match mode {
                ContentMigrationMode::Decrypt => !ids.is_empty(),
                ContentMigrationMode::Encrypt | ContentMigrationMode::Reencrypt => {
                    json_needs_sealing(&payload)
                        || (mode == ContentMigrationMode::Reencrypt && {
                            let key = meta.current_key(pool, ring, loaded).await?;
                            ids.iter().any(|id| id != &key.id)
                        })
                }
            };
            if needs {
                let key = if mode == ContentMigrationMode::Decrypt {
                    None
                } else {
                    Some(meta.current_key(pool, ring, loaded).await?)
                };
                if rewrite_event(pool, ring, &meta, key.as_ref()).await? {
                    progress.updated += 1;
                }
            }
            progress.scanned += 1;
            cursor = Some(meta.id);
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
    original: &ContentRow,
    key: Option<&rakazo_auth::content_crypto::DataKey>,
) -> Result<bool> {
    let id = original.id.as_str();
    let mut tx = pool.begin().await.map_err(|_| original.error("begin"))?;
    let row = sqlx::query(
        r#"SELECT payload, "spaceId" AS space_id, "threadId" AS owner
           FROM events WHERE id = $1 FOR UPDATE"#,
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| original.error("read locked row"))?;
    let Some(row) = row else {
        tx.rollback()
            .await
            .map_err(|_| original.error("rollback"))?;
        return Ok(false);
    };
    let meta = ContentRow::decode(&row, original.table, original.id.clone())?;
    if let Some(key) = key {
        meta.check_space(key)?;
    }
    let payload: JsonValue = meta.get(&row, "payload")?;

    let loc = meta.location("payload");
    let plain = open_json(
        ContentSource::Transaction(&mut tx),
        Some(ring),
        &meta.space_id,
        &loc,
        payload,
    )
    .await
    .map_err(|_| meta.error("payload"))?;
    let written = match key {
        Some(key) => seal_event_payload(key, &loc, &plain),
        None => plain,
    };
    sqlx::query("UPDATE events SET payload = $2 WHERE id = $1")
        .bind(id)
        .bind(&written)
        .execute(&mut *tx)
        .await
        .map_err(|_| meta.error("write"))?;
    tx.commit().await.map_err(|_| meta.error("commit"))?;
    Ok(true)
}

async fn migrate_tasks(
    pool: &PgPool,
    ring: &ContentKeyRing,
    mode: ContentMigrationMode,
    batch_size: i64,
    loaded: &mut HashSet<String>,
) -> Result<TableProgress> {
    let mut progress = TableProgress {
        table: "tasks",
        scanned: 0,
        updated: 0,
    };
    let mut cursor: Option<String> = None;
    loop {
        let rows = sqlx::query(
            r#"SELECT id, id::text AS row_label, prompt, "spaceId" AS space_id, "threadId" AS owner
               FROM tasks WHERE ($1::text IS NULL OR id > $1) ORDER BY id LIMIT $2"#,
        )
        .bind(&cursor)
        .bind(batch_size)
        .fetch_all(pool)
        .await
        .map_err(|_| scan_error(progress.table, "read batch"))?;
        for row in &rows {
            let meta = ContentRow::decode_scan(row, progress.table)?;
            let prompt: String = meta.get(row, "prompt")?;
            let encrypted = is_ciphertext(&prompt);
            if encrypted {
                let mut conn = pool
                    .acquire()
                    .await
                    .map_err(|_| meta.error("read connection"))?;
                open_text(
                    &mut conn,
                    Some(ring),
                    &meta.space_id,
                    &meta.location("prompt"),
                    &prompt,
                )
                .await
                .map_err(|_| meta.error("prompt"))?;
            }
            let needs = match mode {
                ContentMigrationMode::Decrypt => encrypted,
                ContentMigrationMode::Encrypt => !encrypted,
                ContentMigrationMode::Reencrypt => {
                    !encrypted
                        || ciphertext_key_id(&prompt)
                            != Some(meta.current_key(pool, ring, loaded).await?.id.as_str())
                }
            };
            if needs {
                let key = if mode == ContentMigrationMode::Decrypt {
                    None
                } else {
                    Some(meta.current_key(pool, ring, loaded).await?)
                };
                if rewrite_task(pool, ring, &meta, key.as_ref()).await? {
                    progress.updated += 1;
                }
            }
            progress.scanned += 1;
            cursor = Some(meta.id);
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
    original: &ContentRow,
    key: Option<&rakazo_auth::content_crypto::DataKey>,
) -> Result<bool> {
    let id = original.id.as_str();
    let mut tx = pool.begin().await.map_err(|_| original.error("begin"))?;
    let row = sqlx::query(
        r#"SELECT prompt, "spaceId" AS space_id, "threadId" AS owner
           FROM tasks WHERE id = $1 FOR UPDATE"#,
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| original.error("read locked row"))?;
    let Some(row) = row else {
        tx.rollback()
            .await
            .map_err(|_| original.error("rollback"))?;
        return Ok(false);
    };
    let meta = ContentRow::decode(&row, original.table, original.id.clone())?;
    if let Some(key) = key {
        meta.check_space(key)?;
    }
    let prompt: String = meta.get(&row, "prompt")?;

    let loc = meta.location("prompt");
    // Typed text may start with the marker; without a key id it is still plaintext.
    let plain = if is_ciphertext(&prompt) {
        open_text(&mut tx, Some(ring), &meta.space_id, &loc, &prompt)
            .await
            .map_err(|_| meta.error("prompt"))?
    } else {
        prompt
    };
    let written = match key {
        Some(key) => seal_text(key, &loc, &plain),
        None => plain,
    };
    sqlx::query("UPDATE tasks SET prompt = $2 WHERE id = $1")
        .bind(id)
        .bind(&written)
        .execute(&mut *tx)
        .await
        .map_err(|_| meta.error("write"))?;
    tx.commit().await.map_err(|_| meta.error("commit"))?;
    Ok(true)
}
