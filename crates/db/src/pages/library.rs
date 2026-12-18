//! The owned-page library writes (PAG-1): list with its
//! keyset cursor, rename, the pin pair (page `pinnedAt`
//! plus the actor's sidebar row), and removal with its
//! post-commit cleanup facts. TS `apps/api/src/content/
//! pages.ts` (`listPages`, `renamePage`, `pinPage`,
//! `removePage`) and `sidebar-pins.ts`.
//!
//! The caller has already established ownership through
//! `require_page`; each write re-scopes by owner and space
//! so a race still cannot cross accounts.

use chrono::{NaiveDateTime, Utc};
use sqlx::{PgPool, QueryBuilder, Row};

use crate::chat_blocks::new_id;
use crate::error::Result;
use crate::pages::access::{SUMMARY_COLUMNS, PageSummary, summary_from_row};
use crate::system_tx::{Isolation, begin};

/// The sidebar cap (TS `MAX_SIDEBAR_PINS`).
pub const MAX_SIDEBAR_PINS: i64 = 200;
/// The position step between sidebar pins (TS `+ 1024`).
const PIN_POSITION_STEP: f64 = 1024.0;

/// One list cursor: the last row of the page before it
/// (TS `ListCursor`; the handler owns the wire encoding).
#[derive(Clone, Debug)]
pub struct ListCursor {
    pub pinned_at: Option<NaiveDateTime>,
    pub updated_at: NaiveDateTime,
    pub id: String,
}

/// TS `escapeSearchWildcards`: backslash first, then the
/// percent sign the LIKE pattern treats as a wildcard.
fn escape_search_wildcards(query: &str) -> String {
    query.replace('\\', "\\\\").replace('%', "\\%")
}

/// The actor's pages, newest pin first (TS `listPages`).
/// `limit` is the caller's take including its look-ahead row.
#[allow(clippy::too_many_arguments)]
pub async fn list_pages(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    bot_id: Option<&str>,
    group_id: Option<&str>,
    query: Option<&str>,
    cursor: Option<&ListCursor>,
    limit: i64,
) -> Result<Vec<PageSummary>> {
    // Postgres stores no NUL byte in text, so a title filter
    // containing one matches no page.
    if query.is_some_and(|query| query.contains('\0')) {
        return Ok(Vec::new());
    }
    let mut builder = QueryBuilder::new(
        "SELECT id, title, \"botId\", \"groupId\", visibility, \"currentVersion\", \
         \"pinnedAt\", icon, \"iconColor\", \"createdAt\", \"updatedAt\" FROM pages \
         WHERE \"spaceId\" = ",
    );
    builder.push_bind(space_id);
    builder.push(" AND \"userId\" = ");
    builder.push_bind(user_id);
    if let Some(group_id) = group_id {
        builder.push(" AND \"groupId\" = ");
        builder.push_bind(group_id);
    }
    if let Some(bot_id) = bot_id {
        builder.push(" AND \"botId\" = ");
        builder.push_bind(bot_id);
        if group_id.is_none() {
            builder.push(" AND \"groupId\" IS NULL");
        }
    }
    if let Some(cursor) = cursor {
        builder.push(" AND (");
        if let Some(pinned_at) = cursor.pinned_at {
            builder.push("\"pinnedAt\" IS NULL OR \"pinnedAt\" < ");
            builder.push_bind(pinned_at);
            builder.push(" OR (\"pinnedAt\" = ");
            builder.push_bind(pinned_at);
            builder.push(" AND (\"updatedAt\" < ");
        } else {
            builder.push("\"pinnedAt\" IS NULL AND (\"updatedAt\" < ");
        }
        builder.push_bind(cursor.updated_at);
        builder.push(" OR (\"updatedAt\" = ");
        builder.push_bind(cursor.updated_at);
        builder.push(" AND id < ");
        builder.push_bind(&cursor.id);
        builder.push(")))");
    }
    if let Some(query) = query {
        builder.push(" AND title ILIKE '%' || ");
        builder.push_bind(escape_search_wildcards(query));
        builder.push(" || '%' ESCAPE '\\'");
    }
    builder.push(
        " ORDER BY \"pinnedAt\" DESC NULLS LAST, \"updatedAt\" DESC, id DESC LIMIT ",
    );
    builder.push_bind(limit);
    let rows = builder.build().fetch_all(pool).await?;
    Ok(rows.iter().map(summary_from_row).collect())
}

/// Rename an owned page (TS `renamePage`): title and the
/// updated stamp move; the fresh summary comes back.
pub async fn rename_page(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    page_id: &str,
    title: &str,
) -> Result<Option<PageSummary>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE pages SET title = $4, \"updatedAt\" = $5 \
         WHERE id = $1 AND \"spaceId\" = $2 AND \"userId\" = $3 \
         RETURNING {SUMMARY_COLUMNS}"
    )))
    .bind(page_id)
    .bind(space_id)
    .bind(user_id)
    .bind(title)
    .bind(Utc::now().naive_utc())
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(summary_from_row))
}

/// What a pin toggle did, for the caller's signals.
#[allow(clippy::large_enum_variant)]
pub enum PinOutcome {
    /// The page (or the pin row) changed; signals follow.
    Done {
        summary: PageSummary,
        page_changed: bool,
        pins_changed: bool,
    },
    /// The sidebar cap refused a new pin.
    LimitReached,
    /// The page vanished between the ownership read and
    /// the transaction.
    PageGone,
}

/// Pin or unpin an owned page (TS `pinPage`): the page's
/// `pinnedAt` tracks the toggle, and the actor's sidebar
/// row follows under the cap, one step past the last pin.
pub async fn pin_page(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    page_id: &str,
    pinned: bool,
) -> Result<PinOutcome> {
    let mut tx = begin(pool, "pin a page", Isolation::ReadCommitted).await?;
    let current = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SUMMARY_COLUMNS} FROM pages \
         WHERE id = $1 AND \"spaceId\" = $2 AND \"userId\" = $3 FOR UPDATE"
    )))
    .bind(page_id)
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(current) = current else {
        return Ok(PinOutcome::PageGone);
    };
    let current = summary_from_row(&current);
    let page_changed = current.pinned_at.is_some() != pinned;
    let mut summary = current;
    if page_changed {
        let stamp = pinned.then(|| Utc::now().naive_utc());
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE pages SET \"pinnedAt\" = $4, \"updatedAt\" = $5 \
             WHERE id = $1 AND \"spaceId\" = $2 AND \"userId\" = $3 \
             RETURNING {SUMMARY_COLUMNS}"
        )))
        .bind(page_id)
        .bind(space_id)
        .bind(user_id)
        .bind(stamp)
        .bind(Utc::now().naive_utc())
        .fetch_one(&mut *tx)
        .await?;
        summary = summary_from_row(&row);
    }
    let mut pins_changed = false;
    if pinned {
        let existing = sqlx::query(
            "SELECT id FROM sidebar_pins WHERE \"spaceId\" = $1 AND \"userId\" = $2 AND \"pageId\" = $3",
        )
        .bind(space_id)
        .bind(user_id)
        .bind(page_id)
        .fetch_optional(&mut *tx)
        .await?;
        if existing.is_none() {
            let count: i64 = sqlx::query(
                "SELECT COUNT(*) FROM sidebar_pins WHERE \"spaceId\" = $1 AND \"userId\" = $2",
            )
            .bind(space_id)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?
            .try_get(0)
            .unwrap_or_default();
            if count >= MAX_SIDEBAR_PINS {
                return Ok(PinOutcome::LimitReached);
            }
            let last: Option<f64> = sqlx::query(
                "SELECT \"position\" FROM sidebar_pins \
                 WHERE \"spaceId\" = $1 AND \"userId\" = $2 ORDER BY \"position\" DESC LIMIT 1",
            )
            .bind(space_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .and_then(|row| row.try_get(0).ok());
            sqlx::query(
                "INSERT INTO sidebar_pins (id, \"spaceId\", \"userId\", \"pageId\", \"position\") \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(new_id("pin_"))
            .bind(space_id)
            .bind(user_id)
            .bind(page_id)
            .bind(last.unwrap_or(0.0) + PIN_POSITION_STEP)
            .execute(&mut *tx)
            .await?;
            pins_changed = true;
        }
    } else {
        let deleted = sqlx::query(
            "DELETE FROM sidebar_pins WHERE \"spaceId\" = $1 AND \"userId\" = $2 AND \"pageId\" = $3",
        )
        .bind(space_id)
        .bind(user_id)
        .bind(page_id)
        .execute(&mut *tx)
        .await?;
        pins_changed = deleted.rows_affected() > 0;
    }
    tx.commit().await?;
    Ok(PinOutcome::Done {
        summary,
        page_changed,
        pins_changed,
    })
}

/// The sealed share row a removal deleted, for the caller
/// to forget from the secret store (TS `removed`).
#[derive(Clone, Debug)]
pub struct RemovedSecret {
    pub id: String,
    pub ciphertext: String,
}

/// What a removal leaves behind for post-commit cleanup.
#[derive(Clone, Debug, Default)]
pub struct RemovedPage {
    pub reviewer_user_ids: Vec<String>,
    pub image_storage_keys: Vec<String>,
    pub removed_secret: Option<RemovedSecret>,
}

/// Remove an owned page and name its leftovers (TS
/// `removePage`): reviewers, picture storage keys, and the
/// share secret row, all read inside the deleting
/// transaction. Child rows follow by cascade.
pub async fn remove_page(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    page_id: &str,
) -> Result<Option<RemovedPage>> {
    let mut tx = begin(pool, "remove a page", Isolation::ReadCommitted).await?;
    let locked = sqlx::query(
        "SELECT id FROM pages WHERE id = $1 AND \"spaceId\" = $2 AND \"userId\" = $3 FOR UPDATE",
    )
    .bind(page_id)
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if locked.is_none() {
        return Ok(None);
    }
    let reviewer_user_ids = sqlx::query(
        "SELECT \"userId\" FROM page_grants WHERE \"pageId\" = $1 AND \"userId\" IS NOT NULL",
    )
    .bind(page_id)
    .fetch_all(&mut *tx)
    .await?
    .iter()
    .filter_map(|row| row.try_get::<Option<String>, _>("userId").ok().flatten())
    .collect();
    let image_storage_keys = sqlx::query(
        "SELECT \"storageKey\" FROM page_images WHERE \"pageId\" = $1",
    )
    .bind(page_id)
    .fetch_all(&mut *tx)
    .await?
    .iter()
    .filter_map(|row| row.try_get::<String, _>("storageKey").ok())
    .collect();
    let deleted = sqlx::query(
        "DELETE FROM pages WHERE id = $1 AND \"spaceId\" = $2 AND \"userId\" = $3 \
         RETURNING \"shareSecretId\"",
    )
    .bind(page_id)
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(deleted) = deleted else {
        return Ok(None);
    };
    let secret_id: Option<String> = deleted.try_get("shareSecretId").ok().flatten();
    let removed_secret = match secret_id {
        Some(secret_id) => {
            let secret = sqlx::query("SELECT id, ciphertext FROM secrets WHERE id = $1")
                .bind(&secret_id)
                .fetch_optional(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM secrets WHERE id = $1")
                .bind(&secret_id)
                .execute(&mut *tx)
                .await?;
            secret.as_ref().map(|row| RemovedSecret {
                id: row.try_get("id").unwrap_or_default(),
                ciphertext: row.try_get("ciphertext").unwrap_or_default(),
            })
        }
        None => None,
    };
    tx.commit().await?;
    Ok(Some(RemovedPage {
        reviewer_user_ids,
        image_storage_keys,
        removed_secret,
    }))
}
