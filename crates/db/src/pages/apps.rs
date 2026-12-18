//! Installed page apps (PAG-9): the bearer-token rows a
//! page opens with on a device. Install serializes on the
//! user row, approves only abilities the current version
//! uses, and enqueues the one-hour `page.app-unused` job
//! in the same transaction. TS
//! `apps/api/src/content/page-apps.ts`.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row, Transaction};

use crate::chat_blocks::new_id;
use crate::error::Result;
use crate::queue::{Job, PgJobQueue};
use crate::system_tx::{Isolation, begin};

/// Enough for every device someone keeps (TS
/// `MAX_APPS_PER_USER`).
pub const MAX_APPS_PER_USER: i64 = 50;
const LAST_USED_RESOLUTION_SECS: i64 = 3_600;
/// The grace the unused-app job waits (TS
/// `UNUSED_APP_GRACE_MS`).
pub const UNUSED_APP_GRACE_SECS: i64 = 3_600;
/// The job an install enqueues (TS `page.app-unused`).
pub const PAGE_APP_UNUSED_TASK: &str = "page.app-unused";

/// The abilities this release knows, in contract order
/// (TS `PAGE_ABILITIES`).
pub const KNOWN_ABILITIES: [&str; 2] = ["ask", "notify"];

/// Stored abilities this release knows, in contract order
/// (TS `knownPageAbilities`).
pub fn known_abilities(values: &[String]) -> Vec<String> {
    KNOWN_ABILITIES
        .iter()
        .filter(|word| values.iter().any(|value| value == **word))
        .map(|word| (*word).to_string())
        .collect()
}

/// Known, asked, and used by the version (TS
/// `approvedPageAbilities`).
pub fn approved_abilities(asked: &[String], used: &[String]) -> Vec<String> {
    KNOWN_ABILITIES
        .iter()
        .filter(|word| {
            asked.iter().any(|value| value == **word) && used.iter().any(|value| value == **word)
        })
        .map(|word| (*word).to_string())
        .collect()
}

/// SHA-256 hex of the whole token, the stored form (TS
/// `hashPageAppToken`).
pub fn hash_app_token(token: &str) -> String {
    rakazo_auth::hash_session_token(token)
}

/// Whether the token has the minted form: the prefix plus
/// 43 base64url characters (TS `PAGE_APP_TOKEN`).
pub fn is_app_token_form(token: &str) -> bool {
    let Some(rest) = token.strip_prefix("rkpa_") else {
        return false;
    };
    rest.len() == 43
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// What an install created, minus the token itself.
#[derive(Clone, Debug)]
pub struct InstalledApp {
    pub app_id: String,
    pub title: String,
    pub icon: Option<String>,
    /// The stored colour word; the handler validates it.
    pub icon_color: Option<String>,
}

/// How an install ended.
pub enum InstallOutcome {
    Installed(InstalledApp),
    /// The page is not the caller's in this space.
    PageGone,
    /// The caller's app count is at the cap.
    TooMany,
}

/// Install an app for the caller's own page (TS
/// `installPageApp`): one system transaction, user lock,
/// page lock, cap, approved abilities, the unused job.
pub async fn install_app(
    pool: &PgPool,
    user_id: &str,
    space_id: &str,
    page_id: &str,
    session_id: Option<&str>,
    asked: &[String],
    token: &str,
) -> Result<InstallOutcome> {
    let mut tx = begin(pool, "install a page app", Isolation::ReadCommitted).await?;
    sqlx::query("SELECT id FROM \"user\" WHERE id = $1 FOR NO KEY UPDATE")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    let page = sqlx::query(
        r#"SELECT id, title, icon, "iconColor", "currentVersion" FROM pages
           WHERE id = $1 AND "spaceId" = $2 AND "userId" = $3 FOR NO KEY UPDATE"#,
    )
    .bind(page_id)
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(page) = page else {
        return Ok(InstallOutcome::PageGone);
    };
    let count: i64 = sqlx::query("SELECT COUNT(*) FROM page_apps WHERE \"userId\" = $1")
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?
        .try_get(0)
        .unwrap_or_default();
    if count >= MAX_APPS_PER_USER {
        return Ok(InstallOutcome::TooMany);
    }
    let current_version: i32 = page.try_get("currentVersion").unwrap_or_default();
    let used: Vec<String> = sqlx::query(
        "SELECT abilities FROM page_versions WHERE \"pageId\" = $1 AND version = $2",
    )
    .bind(page_id)
    .bind(current_version)
    .fetch_optional(&mut *tx)
    .await?
    .and_then(|row| row.try_get("abilities").ok())
    .unwrap_or_default();
    let app_id = new_id("app");
    sqlx::query(
        r#"INSERT INTO page_apps (id, "pageId", "userId", "spaceId", "sessionId", "tokenHash", abilities)
           VALUES ($1, $2, $3, $4, $5, $6, $7)"#,
    )
    .bind(&app_id)
    .bind(page_id)
    .bind(user_id)
    .bind(space_id)
    .bind(session_id)
    .bind(hash_app_token(token))
    .bind(approved_abilities(asked, &used))
    .execute(&mut *tx)
    .await?;
    let job = Job {
        name: PAGE_APP_UNUSED_TASK.to_owned(),
        payload: json!({ "appId": app_id }),
        queue_name: None,
        available_at: Some(Utc::now() + chrono::Duration::seconds(UNUSED_APP_GRACE_SECS)),
        max_attempts: None,
        replace_key: Some(format!("page-app-unused:{app_id}")),
    };
    PgJobQueue::enqueue_in(&mut tx, &job).await?;
    tx.commit().await?;
    Ok(InstallOutcome::Installed(InstalledApp {
        app_id,
        title: page.try_get("title").unwrap_or_default(),
        icon: page.try_get("icon").ok().flatten(),
        icon_color: page.try_get("iconColor").ok().flatten(),
    }))
}

/// Delete one of the caller's own apps (TS
/// `removePageApp`); an unknown id deletes nothing.
pub async fn remove_app(pool: &PgPool, user_id: &str, app_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM page_apps WHERE id = $1 AND \"userId\" = $2")
        .bind(app_id)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete an app by id alone (TS `revokePageAppToken`).
pub async fn revoke_app(pool: &PgPool, app_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM page_apps WHERE id = $1")
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete the app only while it was never used (TS the
/// `page.app-unused` handler).
pub async fn delete_unused_app(pool: &PgPool, app_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM page_apps WHERE id = $1 AND \"lastUsedAt\" IS NULL")
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Who a valid token acts as, and on which page.
#[derive(Clone, Debug)]
pub struct AppAccess {
    pub app_id: String,
    pub page_id: String,
    pub space_id: String,
    pub user_id: String,
    pub email: String,
    /// The known abilities the app holds, contract order.
    pub abilities: Vec<String>,
}

/// The app a bearer token belongs to (TS
/// `pageAppFromToken`): the right form, a live row, an
/// active owner still a member of the app's space. A use
/// stamps `lastUsedAt` when unset or over an hour old.
pub async fn app_from_token(pool: &PgPool, token: &str, now: NaiveDateTime) -> Result<Option<AppAccess>> {
    if !is_app_token_form(token) {
        return Ok(None);
    }
    let row = sqlx::query(
        r#"SELECT a.id, a."pageId", a."spaceId", a.abilities, a."lastUsedAt",
                  a."userId", u.email, u."deactivatedAt"
           FROM page_apps a JOIN "user" u ON u.id = a."userId"
           WHERE a."tokenHash" = $1"#,
    )
    .bind(hash_app_token(token))
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.try_get::<Option<NaiveDateTime>, _>("deactivatedAt").ok().flatten().is_some() {
        return Ok(None);
    }
    let space_id: String = row.try_get("spaceId").unwrap_or_default();
    let user_id: String = row.try_get("userId").unwrap_or_default();
    let member = sqlx::query(
        "SELECT 1 FROM space_members WHERE \"userId\" = $1 AND \"spaceId\" = $2",
    )
    .bind(&user_id)
    .bind(&space_id)
    .fetch_optional(pool)
    .await?;
    if member.is_none() {
        return Ok(None);
    }
    let app_id: String = row.try_get("id").unwrap_or_default();
    let last_used: Option<NaiveDateTime> = row.try_get("lastUsedAt").ok().flatten();
    let stale = last_used.is_none_or(|at| (now - at).num_seconds() > LAST_USED_RESOLUTION_SECS);
    if stale {
        sqlx::query("UPDATE page_apps SET \"lastUsedAt\" = $2 WHERE id = $1")
            .bind(&app_id)
            .bind(now)
            .execute(pool)
            .await?;
    }
    Ok(Some(AppAccess {
        app_id,
        page_id: row.try_get("pageId").unwrap_or_default(),
        space_id,
        user_id,
        email: row.try_get("email").unwrap_or_default(),
        abilities: known_abilities(&row.try_get::<Vec<String>, _>("abilities").unwrap_or_default()),
    }))
}

/// Re-approve an app's abilities against the page's
/// current version (TS `setPageAppAbilities`): app lock
/// order is app read, then page `FOR NO KEY UPDATE`.
/// None when the app or the page is gone.
pub async fn set_app_abilities(
    pool: &PgPool,
    app_id: &str,
    asked: &[String],
) -> Result<Option<Vec<String>>> {
    let mut tx = begin(pool, "approve page app abilities", Isolation::ReadCommitted).await?;
    let app = sqlx::query("SELECT \"pageId\" FROM page_apps WHERE id = $1")
        .bind(app_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(app) = app else {
        return Ok(None);
    };
    let page_id: String = app.try_get("pageId").unwrap_or_default();
    let page = sqlx::query(
        "SELECT \"currentVersion\" FROM pages WHERE id = $1 FOR NO KEY UPDATE",
    )
    .bind(&page_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(page) = page else {
        return Ok(None);
    };
    let current_version: i32 = page.try_get("currentVersion").unwrap_or_default();
    let used: Vec<String> = sqlx::query(
        "SELECT abilities FROM page_versions WHERE \"pageId\" = $1 AND version = $2",
    )
    .bind(&page_id)
    .bind(current_version)
    .fetch_optional(&mut *tx)
    .await?
    .and_then(|row| row.try_get("abilities").ok())
    .unwrap_or_default();
    let approved = approved_abilities(asked, &used);
    let updated = sqlx::query("UPDATE page_apps SET abilities = $2 WHERE id = $1")
        .bind(app_id)
        .bind(&approved)
        .execute(&mut *tx)
        .await?;
    if updated.rows_affected() == 0 {
        return Ok(None);
    }
    tx.commit().await?;
    Ok(Some(approved))
}

/// ISO text for a stored stamp (TS `toISOString`).
fn iso_text(stamp: NaiveDateTime) -> String {
    stamp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// One value that differs whenever the app's page or the
/// owner's saved values change (TS `pageAppVersion`).
pub async fn app_version_value(pool: &PgPool, page_id: &str, user_id: &str) -> Result<String> {
    let page = sqlx::query(
        r#"SELECT "currentVersion", "updatedAt", title, icon, "iconColor"
           FROM pages WHERE id = $1"#,
    )
    .bind(page_id)
    .fetch_optional(pool)
    .await?;
    let state_at: Option<NaiveDateTime> = sqlx::query(
        "SELECT \"updatedAt\" FROM page_reader_states WHERE \"pageId\" = $1 AND \"userId\" = $2",
    )
    .bind(page_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?
    .and_then(|row| row.try_get("updatedAt").ok());
    let page_json = page.as_ref().map(|row| {
        json!({
            "currentVersion": row.try_get::<i32, _>("currentVersion").unwrap_or_default(),
            "updatedAt": row
                .try_get::<NaiveDateTime, _>("updatedAt")
                .map(iso_text)
                .unwrap_or_default(),
            "title": row.try_get::<String, _>("title").unwrap_or_default(),
            "icon": row.try_get::<Option<String>, _>("icon").ok().flatten(),
            "iconColor": row.try_get::<Option<String>, _>("iconColor").ok().flatten(),
        })
    });
    Ok(json!([
        page_json,
        state_at.map(iso_text),
    ])
    .to_string())
}

/// End every app the ended session installed (TS X1
/// `end_session`): the session column has no foreign key,
/// so sign-out does this in code.
pub async fn end_session_apps(
    tx: &mut Transaction<'_, sqlx::Postgres>,
    session_id: &str,
) -> Result<()> {
    sqlx::query("DELETE FROM page_apps WHERE \"sessionId\" = $1")
        .bind(session_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Hand a replaced session's apps to the session that
/// replaces it (TS X1 `move_session`); a replaced session
/// ends none.
pub async fn move_session_apps(
    tx: &mut Transaction<'_, sqlx::Postgres>,
    old_session_id: &str,
    new_session_id: &str,
) -> Result<()> {
    sqlx::query("UPDATE page_apps SET \"sessionId\" = $2 WHERE \"sessionId\" = $1")
        .bind(old_session_id)
        .bind(new_session_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// End all of one person's apps (TS X1 `end_all`).
pub async fn end_all_apps(tx: &mut Transaction<'_, sqlx::Postgres>, user_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM page_apps WHERE \"userId\" = $1")
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The unused job's fire time for an install (plan J1):
/// one hour out, as a UTC stamp.
pub fn unused_fire_time(now: DateTime<Utc>) -> DateTime<Utc> {
    now + chrono::Duration::seconds(UNUSED_APP_GRACE_SECS)
}

/// The stored picture one version shows (TS
/// `findPageVersionImage`): the version's images map must
/// name the id, and the page must be the reader's own.
#[derive(Clone, Debug)]
pub struct StoredPageImage {
    pub space_id: String,
    pub mime_type: String,
    pub storage_key: String,
}

pub async fn page_image_for_version(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    page_id: &str,
    version: i32,
    image_id: &str,
) -> Result<Option<StoredPageImage>> {
    let owned = sqlx::query(
        "SELECT id FROM pages WHERE id = $1 AND \"spaceId\" = $2 AND \"userId\" = $3",
    )
    .bind(page_id)
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    if owned.is_none() {
        return Ok(None);
    }
    let stored = sqlx::query(
        "SELECT images FROM page_versions WHERE \"pageId\" = $1 AND version = $2",
    )
    .bind(page_id)
    .bind(version)
    .fetch_optional(pool)
    .await?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let images: Value = stored.try_get("images").unwrap_or(Value::Null);
    let named = images
        .as_object()
        .is_some_and(|map| map.values().any(|value| value.as_str() == Some(image_id)));
    if !named {
        return Ok(None);
    }
    let row = sqlx::query(
        r#"SELECT "spaceId", "mimeType", "storageKey" FROM page_images
           WHERE id = $1 AND "pageId" = $2"#,
    )
    .bind(image_id)
    .bind(page_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(|row| StoredPageImage {
        space_id: row.try_get("spaceId").unwrap_or_default(),
        mime_type: row.try_get("mimeType").unwrap_or_default(),
        storage_key: row.try_get("storageKey").unwrap_or_default(),
    }))
}
