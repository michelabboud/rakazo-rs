//! Written messages (S11): records spool to a private
//! file while the space's records stream, then land in
//! batches sealed with search tokens, ids remapped,
//! running helpers settled, thread sequences advanced.
//! TS source: `account-import.ts` (`importMessage`,
//! `writeMessages`).

use std::io::{BufRead, Write as _};

use chrono::{DateTime, Utc};
use rakazo_auth::content_crypto::{ContentLocation, DataKey};
use rakazo_contracts::account::AccountExportRecord;
use serde_json::Value;

use super::{ImportDeps, ImportFailure, SpaceImport, missing, tenant_write, unreadable};

fn ts(value: &rakazo_contracts::ids::IsoDate) -> DateTime<Utc> {
    value.to_chrono().with_timezone(&Utc)
}

/// Spooling one message record: a left-out thread's
/// messages are left out with it; seq order is checked
/// against the thread's running maximum.
pub fn spool_message(
    space: &mut SpaceImport,
    source_id: &str,
    thread_id: &str,
    seq: i64,
    raw_line: &[u8],
) -> Result<(), ImportFailure> {
    if space.left_out.contains(thread_id) {
        return space.leave_out(source_id);
    }
    space.new_id(source_id)?;
    match space.thread_seqs.get(thread_id) {
        None => Err(unreadable()),
        Some(&next) if next >= 0 && seq < next => Err(unreadable()),
        Some(_) => {
            let path = space
                .messages_path
                .get_or_insert_with(|| space.temp_dir.join("messages.jsonl"));
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(ImportFailure::internal)?;
            file.write_all(raw_line)
                .map_err(ImportFailure::internal)?;
            file.write_all(b"\n").map_err(ImportFailure::internal)?;
            Ok(())
        }
    }
}

struct Prepared {
    id: String,
    thread_id: String,
    seq: i64,
    role: String,
    blocks: Value,
    bot_id: Option<String>,
    reply_to: Option<String>,
    reply_quote: Option<String>,
    reply_quotes: Option<Value>,
    pinned_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

/// Flushes the spool: parse, remap, settle, seal, insert
/// in batches, then advance each thread's sequence.
pub async fn write_messages(
    deps: &ImportDeps<'_>,
    user_id: &str,
    space: &mut SpaceImport,
) -> Result<(), ImportFailure> {
    let Some(path) = space.messages_path.clone() else {
        return Ok(());
    };
    let key: Option<DataKey> = match deps.ring {
        Some(ring) => {
            crate::space_keys::ensure_current_key(deps.pool, ring, &space.space_id).await?
        }
        None => None,
    };
    let file = std::fs::File::open(&path).map_err(ImportFailure::internal)?;
    let lines = std::io::BufReader::new(file).lines();
    let mut batch: Vec<Prepared> = Vec::new();
    for line in lines {
        let line = line.map_err(ImportFailure::internal)?;
        if line.is_empty() {
            continue;
        }
        let record: AccountExportRecord =
            serde_json::from_str(&line).map_err(|_| unreadable())?;
        let AccountExportRecord::Message {
            id,
            thread_id,
            seq,
            role,
            blocks,
            bot_id,
            reply_to_message_id,
            reply_quote,
            pinned_at,
            reply_quotes,
            created_at,
        } = record
        else {
            return Err(unreadable());
        };
        let new_thread = space.mapped(thread_id.as_str())?;
        let current = space
            .thread_seqs
            .get(thread_id.as_str())
            .copied()
            .ok_or_else(missing)?;
        if seq > current {
            space.thread_seqs.insert(thread_id.as_str().to_owned(), seq);
        }
        let remapped = rakazo_core::account_archive::remap_page_links(
            &rakazo_core::account_archive::remap_ids(&blocks, &space.ids),
            &space.ids,
        );
        let elements = remapped.as_array().cloned().unwrap_or_default();
        let blocks =
            Value::Array(rakazo_core::account_archive::settle_running_helpers(
                &elements,
            ));
        batch.push(Prepared {
            id: space.ids.get(id.as_str()).cloned().ok_or_else(missing)?,
            thread_id: new_thread,
            seq,
            role,
            blocks,
            bot_id: space.optional(bot_id.as_ref().map(|v| v.as_str())),
            reply_to: space.optional(reply_to_message_id.as_ref().map(|v| v.as_str())),
            reply_quote,
            reply_quotes,
            pinned_at: pinned_at.as_ref().map(ts),
            created_at: ts(&created_at),
        });
        if batch.len() >= 100 {
            insert_batch(
                deps,
                user_id,
                &space.space_id.clone(),
                key.as_ref(),
                std::mem::take(&mut batch),
            )
            .await?;
        }
    }
    if !batch.is_empty() {
        insert_batch(
            deps,
            user_id,
            &space.space_id.clone(),
            key.as_ref(),
            batch,
        )
        .await?;
    }
    let _ = std::fs::remove_file(&path);
    space.messages_path = None;
    let mut tx = tenant_write(deps.pool, &space.space_id.clone(), user_id).await?;
    for (source_thread, seq) in &space.thread_seqs {
        if *seq < 0 {
            continue;
        }
        let thread_id = space.mapped(source_thread)?;
        sqlx::query(r#"UPDATE "threads" SET "nextMessageSeq" = $2 WHERE id = $1"#)
            .bind(&thread_id)
            .bind((*seq + 1) as i32)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn insert_batch(
    deps: &ImportDeps<'_>,
    user_id: &str,
    space_id: &str,
    key: Option<&DataKey>,
    batch: Vec<Prepared>,
) -> Result<(), ImportFailure> {
    let mut tx = tenant_write(deps.pool, space_id, user_id).await?;
    for message in batch {
        let location = ContentLocation {
            table: "messages".to_owned(),
            column: "blocks".to_owned(),
            row_id: message.id.clone(),
            owner: message.thread_id.clone(),
        };
        let blocks = match key {
            Some(key) => {
                rakazo_auth::content_rows::seal_message_blocks(key, &location, &message.blocks)
            }
            None => message.blocks.clone(),
        };
        let search_tokens: Vec<i32> = match key {
            Some(key) => {
                rakazo_auth::content_rows::message_search_tokens(key, &message.blocks, None)
            }
            None => Vec::new(),
        };
        let reply_quotes = match (&key, &message.reply_quotes) {
            (Some(key), Some(quotes)) => {
                let location = ContentLocation {
                    table: "messages".to_owned(),
                    column: "replyQuotes".to_owned(),
                    row_id: message.id.clone(),
                    owner: message.thread_id.clone(),
                };
                Some(rakazo_auth::content_rows::seal_reply_quotes(
                    key, &location, quotes,
                ))
            }
            (_, quotes) => quotes.clone(),
        };
        sqlx::query(
            r#"INSERT INTO "messages"
               ("id", "threadId", seq, role, blocks, "botId", "authorUserId",
                "replyToMessageId", "replyQuote", "replyQuotes", "pinnedAt",
                "searchTokens", "createdAt")
               VALUES ($1, $2, $3, $4, $5, $6, NULL, $7, $8, $9, $10, $11, $12)"#,
        )
        .bind(&message.id)
        .bind(&message.thread_id)
        .bind(message.seq as i32)
        .bind(&message.role)
        .bind(blocks)
        .bind(&message.bot_id)
        .bind(&message.reply_to)
        .bind(&message.reply_quote)
        .bind(reply_quotes)
        .bind(message.pinned_at)
        .bind(search_tokens)
        .bind(message.created_at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}
