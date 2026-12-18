//! Owned-page reads (PAG-1): the summary row every page
//! procedure starts from, plus the stored version and owner
//! a get returns. TS `apps/api/src/content/pages.ts`
//! (`requirePage`, `getPageSummary`, `getPage`).

use chrono::NaiveDateTime;
use serde_json::Value;
use sqlx::{PgPool, Row};

use crate::error::Result;

/// The columns `summarySelect` reads, in row order.
pub(crate) const SUMMARY_COLUMNS: &str = r#"id, title, "botId", "groupId", visibility,
    "currentVersion", "pinnedAt", icon, "iconColor", "createdAt", "updatedAt", "shareSecretId",
    "memberUserId""#;

/// One owned page as the summary procedures render it
/// (TS `PageSummary` before its JSON shaping).
#[derive(Clone, Debug)]
pub struct PageSummary {
    pub id: String,
    pub title: String,
    pub bot_id: Option<String>,
    pub group_id: Option<String>,
    /// The stored visibility word; the handler maps anything
    /// but `link`/`people` to `private`, as TS does.
    pub visibility: String,
    pub current_version: i32,
    pub pinned_at: Option<NaiveDateTime>,
    pub icon: Option<String>,
    pub icon_color: Option<String>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    /// The sealed share-token row, for the get's link URL
    /// (TS `requirePage` selects it beside the summary).
    pub share_secret_id: Option<String>,
    /// The private-chat member the page was made in, when
    /// it was (TS `memberUserId`; the ask route pins its
    /// chat to that conversation).
    pub member_user_id: Option<String>,
}

/// The stored version a get reads back.
#[derive(Clone, Debug)]
pub struct PageVersionDetail {
    pub id: String,
    pub code: String,
    /// The raw JSONB column; the handler validates it into
    /// the images map (TS `pageVersionImages`).
    pub images: Value,
    pub abilities: Vec<String>,
}

/// A get's full read: summary, the requested version number,
/// its stored row when present, and the owner's card fields.
#[derive(Clone, Debug)]
pub struct PageDetail {
    pub summary: PageSummary,
    pub version: i32,
    pub stored: Option<PageVersionDetail>,
    pub owner_name: String,
    pub owner_image: Option<String>,
}

pub(crate) fn summary_from_row(row: &sqlx::postgres::PgRow) -> PageSummary {
    PageSummary {
        id: row.try_get("id").unwrap_or_default(),
        title: row.try_get("title").unwrap_or_default(),
        bot_id: row.try_get("botId").ok().flatten(),
        group_id: row.try_get("groupId").ok().flatten(),
        visibility: row.try_get("visibility").unwrap_or_default(),
        current_version: row.try_get("currentVersion").unwrap_or_default(),
        pinned_at: row.try_get("pinnedAt").ok().flatten(),
        icon: row.try_get("icon").ok().flatten(),
        icon_color: row.try_get("iconColor").ok().flatten(),
        created_at: row
            .try_get("createdAt")
            .unwrap_or_else(|_| NaiveDateTime::default()),
        updated_at: row
            .try_get("updatedAt")
            .unwrap_or_else(|_| NaiveDateTime::default()),
        share_secret_id: row.try_get("shareSecretId").ok().flatten(),
        member_user_id: row.try_get("memberUserId").ok().flatten(),
    }
}

/// One secret row's sealed ciphertext by id (TS the
/// `secret.findUnique` in `shareUrlFor`).
pub async fn page_secret_ciphertext(pool: &PgPool, secret_id: &str) -> Result<Option<String>> {
    let row = sqlx::query("SELECT ciphertext FROM secrets WHERE id = $1")
        .bind(secret_id)
        .fetch_optional(pool)
        .await?;
    Ok(row
        .as_ref()
        .and_then(|row| row.try_get::<String, _>("ciphertext").ok()))
}

/// The actor's own page row, or none when it is not theirs
/// (TS `requirePage`, whose miss answers as not found).
pub async fn require_page(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    page_id: &str,
) -> Result<Option<PageSummary>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SUMMARY_COLUMNS} FROM pages \
         WHERE id = $1 AND \"spaceId\" = $2 AND \"userId\" = $3"
    )))
    .bind(page_id)
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(summary_from_row))
}

/// The get read: the owned summary, the stored version at
/// the requested number, and the actor's own card fields.
pub async fn page_detail(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    page_id: &str,
    version: Option<i32>,
) -> Result<Option<PageDetail>> {
    let Some(summary) = require_page(pool, space_id, user_id, page_id).await? else {
        return Ok(None);
    };
    let number = version.unwrap_or(summary.current_version);
    let stored = sqlx::query(
        r#"SELECT id, code, images, abilities FROM page_versions
           WHERE "pageId" = $1 AND version = $2"#,
    )
    .bind(page_id)
    .bind(number)
    .fetch_optional(pool)
    .await?;
    let owner = sqlx::query(r#"SELECT name, image FROM "user" WHERE id = $1"#)
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    let (owner_name, owner_image) = match &owner {
        Some(row) => (
            row.try_get::<String, _>("name").unwrap_or_default(),
            row.try_get::<Option<String>, _>("image").ok().flatten(),
        ),
        None => (String::new(), None),
    };
    Ok(Some(PageDetail {
        version: number,
        stored: stored.as_ref().map(|row| PageVersionDetail {
            id: row.try_get("id").unwrap_or_default(),
            code: row.try_get("code").unwrap_or_default(),
            images: row.try_get("images").unwrap_or(Value::Null),
            abilities: row.try_get("abilities").unwrap_or_default(),
        }),
        owner_name,
        owner_image,
        summary,
    }))
}
