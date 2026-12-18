//! A reader's saved values on a page (PAG-9's state
//! route; the full review surface is PAG-3). Values store
//! as `[key, value]` entry pairs; a save merges under the
//! key and byte caps, oldest entries falling off the
//! front. TS `packages/db/src/pages/page-reader-state.ts`
//! with `PageStateSchema` from the contracts.

use chrono::{NaiveDateTime, Utc};
use serde_json::{Map, Value};
use sqlx::{PgPool, Row};

use crate::error::Result;
use crate::system_tx::{Isolation, begin};

/// The byte cap for one reader's values (TS
/// `PAGE_STATE_MAX_BYTES`).
pub const PAGE_STATE_MAX_BYTES: usize = 64 * 1024;
/// The key cap for one reader's values (TS
/// `PAGE_STATE_MAX_KEYS`).
pub const PAGE_STATE_MAX_KEYS: usize = 100;
const PAGE_STATE_MAX_DEPTH: u32 = 6;

type Entries = Vec<(String, Value)>;

/// A key the schema accepts: 1 to 64 of the key alphabet,
/// never `__proto__` (TS `PAGE_STATE_KEY`).
fn key_ok(key: &str) -> bool {
    !key.is_empty()
        && key.chars().count() <= 64
        && key != "__proto__"
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '-'))
}

/// Plain-JSON values only, nested at most six deep (TS
/// `pageStateValue` at depth 1).
fn value_ok(value: &Value, depth: u32) -> bool {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => true,
        Value::Number(number) => number.as_f64().is_some_and(f64::is_finite),
        Value::Array(items) => {
            depth <= PAGE_STATE_MAX_DEPTH && items.iter().all(|item| value_ok(item, depth + 1))
        }
        Value::Object(map) => {
            depth <= PAGE_STATE_MAX_DEPTH && map.values().all(|item| value_ok(item, depth + 1))
        }
    }
}

/// The UTF-8 byte length of the values as JSON text (TS
/// `pageStateBytes`).
fn state_bytes(entries: &Entries) -> usize {
    let map: Map<String, Value> = entries.iter().cloned().collect();
    serde_json::to_string(&Value::Object(map))
        .map(|text| text.len())
        .unwrap_or(usize::MAX)
}

/// The schema refusal for a merged map, in schema order:
/// key count, plain values, then bytes. None when it fits.
fn schema_refusal(entries: &Entries) -> Option<&'static str> {
    if entries.len() > PAGE_STATE_MAX_KEYS {
        return Some("A page saves at most 100 values for each reader");
    }
    if entries.iter().any(|(_, value)| !value_ok(value, 1)) {
        return Some("Saved page values must be plain JSON");
    }
    if state_bytes(entries) > PAGE_STATE_MAX_BYTES {
        return Some("A page saves at most 64 KB for each reader");
    }
    None
}

/// Parse a stored entries column; a value that does not
/// parse as entries under the schema reads as none (TS
/// `storedEntries` with its fallback).
fn stored_entries(raw: &Value) -> Option<Entries> {
    let Value::Array(items) = raw else {
        return None;
    };
    let mut entries: Entries = Vec::with_capacity(items.len());
    for item in items {
        let Value::Array(pair) = item else {
            return None;
        };
        let [Value::String(key), value] = pair.as_slice() else {
            return None;
        };
        if !key_ok(key) {
            return None;
        }
        entries.push((key.clone(), value.clone()));
    }
    if schema_refusal(&entries).is_some() {
        return None;
    }
    Some(entries)
}

/// The owner's saved values, or empty (TS `readPageState`).
pub async fn read_reader_state(
    pool: &PgPool,
    page_id: &str,
    user_id: &str,
) -> Result<Map<String, Value>> {
    let row = sqlx::query("SELECT values FROM page_reader_states WHERE \"pageId\" = $1 AND \"userId\" = $2")
        .bind(page_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Ok(Map::new());
    };
    let raw: Value = row.try_get("values").unwrap_or(Value::Null);
    Ok(match stored_entries(&raw) {
        Some(entries) => entries.into_iter().collect(),
        None => Map::new(),
    })
}

/// Why a save stopped: the merged values still break the
/// schema, or the page is not the reader's to save on.
pub enum SaveRefusal {
    Limit(&'static str),
    PageGone,
}

/// Save values for one reader on one page (TS
/// `savePageState`): merge over the stored entries, trim
/// the front under the caps, refuse what still does not
/// fit.
pub async fn save_reader_state(
    pool: &PgPool,
    space_id: &str,
    page_id: &str,
    user_id: &str,
    values: &Map<String, Value>,
) -> Result<std::result::Result<(), SaveRefusal>> {
    let mut tx = begin(pool, "save page reader state", Isolation::ReadCommitted).await?;
    let locked = sqlx::query(
        "SELECT id FROM pages WHERE id = $1 AND \"spaceId\" = $2 AND \"userId\" = $3 FOR UPDATE",
    )
    .bind(page_id)
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if locked.is_none() {
        return Ok(Err(SaveRefusal::PageGone));
    }
    let row = sqlx::query(
        "SELECT id, values FROM page_reader_states WHERE \"pageId\" = $1 AND \"userId\" = $2",
    )
    .bind(page_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let saved: Entries = match &row {
        Some(row) => {
            let raw: Value = row.try_get("values").unwrap_or(Value::Null);
            stored_entries(&raw).unwrap_or_default()
        }
        None => Vec::new(),
    };
    let changed: Vec<(String, Value)> = values.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let changed_count = changed.len();
    let mut kept: Entries = saved
        .iter()
        .filter(|(key, _)| !values.contains_key(key))
        .cloned()
        .collect();
    kept.extend(changed);
    while kept.len() > changed_count
        && (kept.len() > PAGE_STATE_MAX_KEYS || state_bytes(&kept) > PAGE_STATE_MAX_BYTES)
    {
        kept.remove(0);
    }
    if row.is_some() {
        let saved_map: Map<String, Value> = saved.iter().cloned().collect();
        let kept_map: Map<String, Value> = kept.iter().cloned().collect();
        if saved_map == kept_map {
            tx.commit().await?;
            return Ok(Ok(()));
        }
    }
    if let Some(message) = schema_refusal(&kept) {
        return Ok(Err(SaveRefusal::Limit(message)));
    }
    let stored: Value = Value::Array(
        kept.iter()
            .map(|(key, value)| Value::Array(vec![Value::String(key.clone()), value.clone()]))
            .collect(),
    );
    let stamp = Utc::now().naive_utc();
    match &row {
        Some(row) => {
            let id: String = row.try_get("id").unwrap_or_default();
            sqlx::query("UPDATE page_reader_states SET values = $2, \"updatedAt\" = $3 WHERE id = $1")
                .bind(id)
                .bind(stored)
                .bind(stamp)
                .execute(&mut *tx)
                .await?;
        }
        None => {
            let id = crate::chat_blocks::new_id("prs");
            sqlx::query(
                r#"INSERT INTO page_reader_states (id, "pageId", "userId", "spaceId", values, "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6)"#,
            )
            .bind(id)
            .bind(page_id)
            .bind(user_id)
            .bind(space_id)
            .bind(stored)
            .bind(stamp)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(Ok(()))
}

/// The saved-values stamp the change stream watches.
pub async fn reader_state_stamp(
    pool: &PgPool,
    page_id: &str,
    user_id: &str,
) -> Result<Option<NaiveDateTime>> {
    let row = sqlx::query(
        "SELECT \"updatedAt\" FROM page_reader_states WHERE \"pageId\" = $1 AND \"userId\" = $2",
    )
    .bind(page_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|row| row.try_get("updatedAt").ok()))
}

/// `values` through the schema, for the route's strict
/// body check: keys in the alphabet, at most the key cap,
/// plain values, within the byte cap.
pub fn values_within_schema(values: &Map<String, Value>) -> bool {
    let entries: Entries = values.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    entries.iter().all(|(key, _)| key_ok(key)) && schema_refusal(&entries).is_none()
}
