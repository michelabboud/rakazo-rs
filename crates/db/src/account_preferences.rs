//! The signed-in account's stored preferences (ACC-3): load the
//! `me` row, save a preference patch (with the labs toggle under
//! lock when one is given), adopt a time zone only while none is
//! saved, and restyle the person's unpinned bots behind the
//! `bot.updated` fanout.
//! TS sources: apps/api/src/routes/account.ts (`preferences.*`),
//! apps/api/src/routes/shared.ts (`meDto` user select),
//! packages/db/src/bots/bot-update.ts (`commitBotUpdate` restyle
//! shape).

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::{PgConnection, PgPool};

use rakazo_contracts::account::toggle_stored_lab;

use crate::{
    error::Result,
    pg_row::column,
    pg_timestamp::optional_utc_timestamp,
    system_tx::{Isolation, begin as system_begin},
};

/// One account's preference-bearing columns (the `meDto` select).
#[derive(Clone, Debug, PartialEq)]
pub struct AccountRow {
    pub user_id: String,
    pub email: String,
    pub name: String,
    pub email_verified: bool,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub bot_avatar_set: String,
    pub composer_model_picker: Option<bool>,
    pub stream_replies: Option<bool>,
    pub notification_sounds: bool,
    pub marketing_email_opt_out_at: Option<DateTime<Utc>>,
    pub labs: Vec<String>,
    pub signup_surface: Option<String>,
    pub billing_trial_used_at: Option<DateTime<Utc>>,
    pub has_signup_survey: bool,
}

/// The preference fields one `preferences/update` may save besides
/// the time zone. Absent stays absent (never nulls the column).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreferencePatch {
    pub locale: Option<String>,
    pub bot_avatar_set: Option<String>,
    pub composer_model_picker: Option<bool>,
    pub stream_replies: Option<bool>,
    pub notification_sounds: Option<bool>,
    /// Product-email opt-out tri-state (ACC-23): outer
    /// `None` leaves the column, `Some(None)` clears it
    /// (subscribed again), `Some(Some(at))` records the
    /// opt-out moment.
    pub marketing_email_opt_out_at: Option<Option<DateTime<Utc>>>,
}

impl PreferencePatch {
    pub fn is_empty(&self) -> bool {
        self.locale.is_none()
            && self.bot_avatar_set.is_none()
            && self.composer_model_picker.is_none()
            && self.stream_replies.is_none()
            && self.notification_sounds.is_none()
            && self.marketing_email_opt_out_at.is_none()
    }
}

/// One labs toggle (P3); `enabled` is already deployment-adjusted
/// by the caller (a deployment-on feature is stored disabled).
#[derive(Clone, Debug, PartialEq)]
pub enum LabsChange {
    None,
    Toggle { feature: String, enabled: bool },
}

impl LabsChange {
    /// The stored list after this change, or `None` when unchanged.
    pub fn apply(&self, current: &[String]) -> Option<Vec<String>> {
        match self {
            LabsChange::None => None,
            LabsChange::Toggle { feature, enabled } => {
                Some(toggle_stored_lab(current, feature, *enabled))
            }
        }
    }
}

const ACCOUNT_COLUMNS: &str = r#"id, email, name, "emailVerified", timezone, locale,
    "botAvatarSet", "composerModelPicker", "streamReplies", "notificationSounds",
    labs, "signupSurface", "billingTrialUsedAt", "marketingEmailOptOutAt""#;

/// Load one account's preference row plus whether a signup survey
/// exists. `None` when there is no such user.
pub async fn load_account(pool: &PgPool, user_id: &str) -> Result<Option<AccountRow>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT {ACCOUNT_COLUMNS} FROM "user" WHERE id = $1"#
    )))
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let has_signup_survey: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM signup_surveys WHERE \"userId\" = $1)")
            .bind(user_id)
            .fetch_one(pool)
            .await?;
    Ok(Some(AccountRow {
        user_id: column(&row, "id")?,
        email: column(&row, "email")?,
        name: column(&row, "name")?,
        email_verified: column(&row, "emailVerified")?,
        timezone: column(&row, "timezone")?,
        locale: column(&row, "locale")?,
        bot_avatar_set: column(&row, "botAvatarSet")?,
        composer_model_picker: column(&row, "composerModelPicker")?,
        stream_replies: column(&row, "streamReplies")?,
        notification_sounds: column(&row, "notificationSounds")?,
        marketing_email_opt_out_at: optional_utc_timestamp(&row, "marketingEmailOptOutAt")?,
        labs: column::<Option<Vec<String>>>(&row, "labs")?.unwrap_or_default(),
        signup_surface: column(&row, "signupSurface")?,
        billing_trial_used_at: optional_utc_timestamp(&row, "billingTrialUsedAt")?,
        has_signup_survey,
    }))
}

/// Apply a patch (and labs, when given) on an open connection.
/// Shared by `save_patch` and the time-zone move so both write the
/// same columns. `labs` is the already-computed next list.
pub(crate) async fn apply_patch(
    conn: &mut PgConnection,
    user_id: &str,
    patch: &PreferencePatch,
    labs: Option<&[String]>,
) -> Result<()> {
    sqlx::query(
        r#"UPDATE "user" SET
             locale = COALESCE($2, locale),
             "botAvatarSet" = COALESCE($3, "botAvatarSet"),
             "composerModelPicker" = COALESCE($4, "composerModelPicker"),
             "streamReplies" = COALESCE($5, "streamReplies"),
             "notificationSounds" = COALESCE($6, "notificationSounds"),
             labs = COALESCE($7, labs),
             "marketingEmailOptOutAt" = CASE WHEN $8 THEN $9
                                             ELSE "marketingEmailOptOutAt" END,
             "updatedAt" = now()
           WHERE id = $1"#,
    )
    .bind(user_id)
    .bind(&patch.locale)
    .bind(&patch.bot_avatar_set)
    .bind(patch.composer_model_picker)
    .bind(patch.stream_replies)
    .bind(patch.notification_sounds)
    .bind(labs.map(|labs| labs.to_vec()))
    .bind(patch.marketing_email_opt_out_at.is_some())
    .bind(patch.marketing_email_opt_out_at.flatten())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Save a patch without a time-zone change (P2, P3): with a labs
/// toggle the row is locked `FOR UPDATE` and read first; without
/// one it is a single `UPDATE`.
pub async fn save_patch(
    pool: &PgPool,
    user_id: &str,
    patch: &PreferencePatch,
    labs_change: &LabsChange,
) -> Result<()> {
    match labs_change {
        LabsChange::None => {
            let mut conn = pool.acquire().await?;
            apply_patch(&mut conn, user_id, patch, None).await
        }
        LabsChange::Toggle { .. } => {
            let mut tx = pool.begin().await?;
            let current: Vec<String> =
                sqlx::query_scalar(r#"SELECT labs FROM "user" WHERE id = $1 FOR UPDATE"#)
                    .bind(user_id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .unwrap_or_default();
            let next = labs_change.apply(&current);
            apply_patch(&mut tx, user_id, patch, next.as_deref()).await?;
            tx.commit().await?;
            Ok(())
        }
    }
}

/// `preferences/adoptTimezone` (A1): set the zone only where none
/// is saved. True when a row changed.
pub async fn adopt_timezone(pool: &PgPool, user_id: &str, timezone: &str) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE "user" SET timezone = $2, "updatedAt" = now()
           WHERE id = $1 AND timezone IS NULL"#,
    )
    .bind(user_id)
    .bind(timezone)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// One bot the restyle pass may touch (P5).
#[derive(Clone, Debug, PartialEq)]
pub struct RestyleBot {
    pub bot_id: String,
    pub space_id: String,
    /// The bot's own thread (`threads."botId"`); bots without one
    /// are skipped by the pass.
    pub thread_id: Option<String>,
}

/// The person's bots not pinned to another set, in every space (P5).
pub async fn bots_to_restyle(
    pool: &PgPool,
    user_id: &str,
    bot_avatar_set: &str,
) -> Result<Vec<RestyleBot>> {
    let mut tx = system_begin(
        pool,
        "list the user's bots to restyle",
        Isolation::ReadCommitted,
    )
    .await?;
    let rows = sqlx::query(
        r#"SELECT b.id, b."spaceId", t.id AS "threadId"
           FROM bots b LEFT JOIN threads t ON t."botId" = b.id
           WHERE b."userId" = $1 AND NOT b."avatarSetPinned" AND b."avatarSet" <> $2
           ORDER BY b.id"#,
    )
    .bind(user_id)
    .bind(bot_avatar_set)
    .fetch_all(&mut *tx)
    .await?;
    Ok(rows
        .iter()
        .map(|row| RestyleBot {
            bot_id: column(row, "id").unwrap_or_default(),
            space_id: column(row, "spaceId").unwrap_or_default(),
            thread_id: column(row, "threadId").unwrap_or_default(),
        })
        .collect())
}

/// Restyle one bot (P5): in one system transaction, the owner's
/// set is re-read `FOR SHARE` (a newer save owns the bot instead),
/// every thread of the bot is locked in id order, the bot row is
/// updated only while unpinned, and one `bot.updated` event per
/// thread is appended. Returns the events written; followers are
/// notified after the commit. A stale set or a since-pinned bot
/// writes nothing and returns 0.
pub async fn restyle_bot(
    pool: &PgPool,
    user_id: &str,
    bot: &RestyleBot,
    bot_avatar_set: &str,
) -> Result<usize> {
    let Some(thread_id) = &bot.thread_id else {
        return Ok(0);
    };
    let mut tx = system_begin(pool, "restyle one bot", Isolation::ReadCommitted).await?;
    let current: Option<String> =
        sqlx::query_scalar(r#"SELECT "botAvatarSet" FROM "user" WHERE id = $1 FOR SHARE"#)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if current.as_deref() != Some(bot_avatar_set) {
        return Ok(0);
    }
    let thread_ids: Vec<String> = sqlx::query_scalar(
        r#"SELECT id FROM threads
           WHERE "spaceId" = $1 AND (id = $2 OR "botId" = $3 OR "memberBotId" = $3)
           ORDER BY id ASC FOR UPDATE"#,
    )
    .bind(&bot.space_id)
    .bind(thread_id.as_str())
    .bind(&bot.bot_id)
    .fetch_all(&mut *tx)
    .await?;
    let target_thread_ids: Vec<String> = if thread_ids.is_empty() {
        vec![thread_id.clone()]
    } else {
        thread_ids
    };
    let updated = sqlx::query(
        r#"UPDATE bots SET "avatarSet" = $2, "updatedAt" = now()
           WHERE id = $1 AND NOT "avatarSetPinned"
           RETURNING id, name, description"#,
    )
    .bind(&bot.bot_id)
    .bind(bot_avatar_set)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(updated) = updated else {
        return Ok(0);
    };
    let payload = json!({
        "botId": column::<String>(&updated, "id")?,
        "name": column::<String>(&updated, "name")?,
        "description": column::<String>(&updated, "description")?,
    });
    let mut notified: Vec<(String, i32)> = Vec::new();
    for thread in &target_thread_ids {
        let seq: i32 = sqlx::query_scalar(
            r#"WITH numbered AS (
                   UPDATE threads t
                   SET "nextEventSeq" = GREATEST(t."nextEventSeq",
                       COALESCE((SELECT MAX(e.seq) + 1 FROM events e WHERE e."threadId" = t.id), 0)) + 1
                   WHERE t.id = $1
                   RETURNING t."spaceId", t."nextEventSeq" - 1 AS seq
               )
               INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId")
               SELECT 'evt_' || gen_random_uuid(), "spaceId", $1, $2, seq, 'bot.updated', $3, NULL
               FROM numbered RETURNING seq"#,
        )
        .bind(thread)
        .bind(&bot.bot_id)
        .bind(&payload)
        .fetch_one(&mut *tx)
        .await?;
        notified.push((thread.clone(), seq));
    }
    tx.commit().await?;
    let count = notified.len();
    for (thread, seq) in notified {
        notify_thread(pool, &thread, seq).await;
    }
    Ok(count)
}

/// Wake thread followers after a committed event (the
/// `notify_cancellation_event` shape).
async fn notify_thread(pool: &PgPool, thread_id: &str, seq: i32) {
    let notification = json!({
        "topic": format!("thread:{thread_id}"),
        "payload": json!({"cursor": seq}).to_string(),
    })
    .to_string();
    let notify = sqlx::query("SELECT pg_notify('rakazo_events', $1)")
        .bind(notification)
        .execute(pool);
    if !matches!(
        tokio::time::timeout(crate::error::CHECKOUT_TIMEOUT, notify).await,
        Ok(Ok(_))
    ) {
        tracing::warn!(thread_id, "bot.updated notification failed");
    }
}
