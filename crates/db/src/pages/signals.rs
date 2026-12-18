//! Page-change signals (PAG-1): the per-person `pages:<id>`
//! scopes a rename, pin, or removal wakes. A failed signal
//! is logged and never fails the caller (TS `signalPage`
//! and `signalPageUsers`, each under a best-effort wrapper).

use sqlx::{PgPool, Row};

use rakazo_contracts::spaces::SpaceChangeKind;

use crate::space_changes;

/// Wake the given people's page scopes once each, skipping
/// repeats (TS `signalPageUsers`).
pub async fn signal_page_users(pool: &PgPool, user_ids: &[String]) {
    let mut seen: Vec<&String> = Vec::new();
    for user_id in user_ids {
        if seen.contains(&user_id) {
            continue;
        }
        seen.push(user_id);
        space_changes::publish(pool, &space_changes::pages_scope(user_id), SpaceChangeKind::Pages)
            .await;
    }
}

/// Wake the page's owner and its people-grant holders on
/// verified, active accounts, plus any former holders the
/// caller names (TS `signalPage`). Best-effort: a failed
/// recipient read only logs.
pub async fn signal_page(pool: &PgPool, page_id: &str, former_users: &[String]) {
    let rows = sqlx::query(
        r#"SELECT p."userId" AS owner_id, g."userId" AS grant_user_id, gu.id AS joined_id
           FROM pages p
           LEFT JOIN page_grants g
             ON g."pageId" = p.id AND p.visibility = 'people'
           LEFT JOIN "user" gu
             ON gu.id = g."userId"
            AND gu."deactivatedAt" IS NULL AND gu."emailVerified"
           WHERE p.id = $1"#,
    )
    .bind(page_id)
    .fetch_all(pool)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(class = "notification", error = %error, "page change signal not sent");
            return;
        }
    };
    let mut recipients: Vec<String> = former_users.to_vec();
    for row in &rows {
        // The owner always hears of their own page; a grant
        // holder only through a verified, active account
        // (the join keeps none other).
        if let Ok(Some(owner)) = row.try_get::<Option<String>, _>("owner_id") {
            recipients.push(owner);
        }
        let joined = row.try_get::<Option<String>, _>("joined_id").ok().flatten();
        if joined.is_some()
            && let Ok(Some(grantee)) = row.try_get::<Option<String>, _>("grant_user_id")
        {
            recipients.push(grantee);
        }
    }
    signal_page_users(pool, &recipients).await;
}
