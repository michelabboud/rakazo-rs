//! Member and shared scratchpads. TS: routes/memory.ts and tasks/scratchpad-tools.ts.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, postgres::PgRow};

use crate::{
    ensure_member_threads,
    pg_row::{column, new_row_id},
    pg_timestamp::utc_timestamp,
    tenant::{Tenant, TenantError},
};

pub struct ScratchpadRepository {
    pool: PgPool,
}

#[derive(Debug, thiserror::Error)]
pub enum ScratchpadError {
    #[error(transparent)]
    Tenant(#[from] TenantError),
    #[error("scratchpad database operation failed")]
    Database(#[from] sqlx::Error),
    #[error("scratchpad resource not found")]
    Missing,
    #[error("shared scratchpad item is locked")]
    Locked,
    #[error("scratchpad draft belongs to a different conversation mode")]
    ChatMoved,
}

pub struct ScratchpadRecord {
    pub id: String,
    pub bot_id: String,
    pub title: String,
    pub status: String,
    pub notes: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl ScratchpadRecord {
    fn from_row(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: column(row, "id")?,
            bot_id: column(row, "botId")?,
            title: column(row, "title")?,
            status: column(row, "status")?,
            notes: column(row, "notes")?,
            created_at: utc_timestamp(row, "createdAt")?,
            updated_at: utc_timestamp(row, "updatedAt")?,
        })
    }
}

pub struct NewScratchpadItem<'a> {
    pub bot_id: &'a str,
    pub title: &'a str,
    pub status: &'a str,
    pub notes: &'a str,
    pub draft_private: Option<bool>,
}

pub struct ScratchpadPatch<'a> {
    pub title: Option<&'a str>,
    pub status: Option<&'a str>,
    pub notes: Option<&'a str>,
}

#[derive(sqlx::FromRow)]
struct LockedBot {
    private: bool,
    creator: String,
}

#[derive(sqlx::FromRow)]
struct EditableItem {
    bot_id: String,
    member_user_id: Option<String>,
}

impl ScratchpadRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn list(
        &self,
        tenant: Tenant<'_>,
        bot_id: &str,
        status: Option<&str>,
        include_done: bool,
    ) -> Result<Vec<ScratchpadRecord>, ScratchpadError> {
        let (mut tx, _) = tenant.begin(&self.pool).await?;
        // Use one mode for the bot check and the item read.
        let private: bool = sqlx::query_scalar(
            r#"SELECT COALESCE("conversationMode" = 'private', false) FROM bots
               WHERE "spaceId" = $1 AND id = $2 AND "archivedAt" IS NULL FOR SHARE"#,
        )
        .bind(tenant.space_id)
        .bind(bot_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(ScratchpadError::Missing)?;
        if private {
            ensure_member_threads(
                &mut *tx,
                tenant.space_id,
                tenant.user_id,
                Some(bot_id),
                false,
            )
            .await?;
        }
        let rows = sqlx::query(
            r#"SELECT id, "botId", title, status, notes, "createdAt", "updatedAt" FROM scratchpad_items
               WHERE "spaceId" = $1 AND "botId" = $2
                 AND "memberUserId" IS NOT DISTINCT FROM $3
                 AND CASE WHEN $4::text IS NOT NULL THEN status = $4
                          ELSE $5 OR status IN ('open', 'parked') END
               ORDER BY "updatedAt" DESC, "createdAt" DESC"#
        )
        .bind(tenant.space_id)
        .bind(bot_id)
        .bind(private.then_some(tenant.user_id))
        .bind(status)
        .bind(include_done)
        .fetch_all(&mut *tx)
        .await?;
        let rows = rows
            .iter()
            .map(ScratchpadRecord::from_row)
            .collect::<Result<_, _>>()?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn create(
        &self,
        tenant: Tenant<'_>,
        new: NewScratchpadItem<'_>,
    ) -> Result<ScratchpadRecord, ScratchpadError> {
        let (mut tx, _) = tenant.begin(&self.pool).await?;
        let before: bool = sqlx::query_scalar(
            r#"SELECT COALESCE("conversationMode" = 'private', false) FROM bots
               WHERE "spaceId" = $1 AND id = $2 AND "archivedAt" IS NULL"#,
        )
        .bind(tenant.space_id)
        .bind(new.bot_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(ScratchpadError::Missing)?;
        let bot = lock_bot(&mut tx, tenant.space_id, new.bot_id, false).await?;
        // Honor the caller's draft, or the mode observed before waiting on the bot.
        if new.draft_private.unwrap_or(before) != bot.private {
            return Err(ScratchpadError::ChatMoved);
        }
        if bot.private {
            ensure_member_threads(
                &mut *tx,
                tenant.space_id,
                tenant.user_id,
                Some(new.bot_id),
                false,
            )
            .await?;
        }
        let row = sqlx::query(
            r#"INSERT INTO scratchpad_items
                    (id, "spaceId", "botId", "userId", "memberUserId", title, status,
                     notes, "createdAt", "updatedAt")
               SELECT $2, b."spaceId", b.id, $4,
                      CASE WHEN b."conversationMode" = 'private' THEN $4 END,
                      $5, $6, $7, stamp, stamp
               FROM bots b CROSS JOIN (SELECT date_trunc('milliseconds', clock_timestamp()) AS stamp) AS ts
               WHERE b."spaceId" = $1 AND b.id = $3 AND b."archivedAt" IS NULL
               RETURNING id, "botId", title, status, notes, "createdAt", "updatedAt""#
        )
        .bind(tenant.space_id)
        .bind(new_row_id()?)
        .bind(new.bot_id)
        .bind(tenant.user_id)
        .bind(new.title)
        .bind(new.status)
        .bind(new.notes)
        .fetch_one(&mut *tx)
        .await?;
        let item = ScratchpadRecord::from_row(&row)?;
        tx.commit().await?;
        Ok(item)
    }

    pub async fn update(
        &self,
        tenant: Tenant<'_>,
        item_id: &str,
        patch: ScratchpadPatch<'_>,
    ) -> Result<ScratchpadRecord, ScratchpadError> {
        let (mut tx, membership) = tenant.begin(&self.pool).await?;
        let item = editable_item(&mut tx, tenant, membership.is_owner, item_id).await?;
        let row = sqlx::query(
            r#"UPDATE scratchpad_items
               SET title = COALESCE($6, title), status = COALESCE($7, status), notes = COALESCE($8, notes),
                   "updatedAt" = CASE WHEN $6 IS NULL AND $7 IS NULL AND $8 IS NULL THEN "updatedAt"
                                      ELSE date_trunc('milliseconds', clock_timestamp()) END
               WHERE "spaceId" = $1 AND id = $2 AND "botId" = $3
                 AND "memberUserId" IS NOT DISTINCT FROM $4
                 AND ("memberUserId" IS NULL OR "memberUserId" = $5)
               RETURNING id, "botId", title, status, notes, "createdAt", "updatedAt""#
        )
        .bind(tenant.space_id)
        .bind(item_id)
        .bind(item.bot_id)
        .bind(item.member_user_id)
        .bind(tenant.user_id)
        .bind(patch.title)
        .bind(patch.status)
        .bind(patch.notes)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(ScratchpadError::Missing)?;
        let item = ScratchpadRecord::from_row(&row)?;
        tx.commit().await?;
        Ok(item)
    }

    pub async fn remove(&self, tenant: Tenant<'_>, item_id: &str) -> Result<(), ScratchpadError> {
        let (mut tx, membership) = tenant.begin(&self.pool).await?;
        let item = editable_item(&mut tx, tenant, membership.is_owner, item_id).await?;
        let deleted = sqlx::query(
            r#"DELETE FROM scratchpad_items
               WHERE "spaceId" = $1 AND id = $2 AND "botId" = $3
                 AND "memberUserId" IS NOT DISTINCT FROM $4
                 AND ("memberUserId" IS NULL OR "memberUserId" = $5)"#,
        )
        .bind(tenant.space_id)
        .bind(item_id)
        .bind(item.bot_id)
        .bind(item.member_user_id)
        .bind(tenant.user_id)
        .execute(&mut *tx)
        .await?;
        if deleted.rows_affected() == 0 {
            return Err(ScratchpadError::Missing);
        }
        tx.commit().await?;
        Ok(())
    }
}

async fn lock_bot(
    conn: &mut PgConnection,
    space_id: &str,
    bot_id: &str,
    include_archived: bool,
) -> Result<LockedBot, ScratchpadError> {
    sqlx::query_as(
        r#"SELECT COALESCE("conversationMode" = 'private', false) AS private, "userId" AS creator
           FROM bots WHERE "spaceId" = $1 AND id = $2 AND ($3 OR "archivedAt" IS NULL)
           FOR NO KEY UPDATE"#,
    )
    .bind(space_id)
    .bind(bot_id)
    .bind(include_archived)
    .fetch_optional(conn)
    .await?
    .ok_or(ScratchpadError::Missing)
}

async fn editable_item(
    conn: &mut PgConnection,
    tenant: Tenant<'_>,
    is_owner: bool,
    item_id: &str,
) -> Result<EditableItem, ScratchpadError> {
    let item: EditableItem = sqlx::query_as(
        r#"SELECT "botId" AS bot_id, "memberUserId" AS member_user_id
           FROM scratchpad_items WHERE "spaceId" = $1 AND id = $2
             AND ("memberUserId" IS NULL OR "memberUserId" = $3)"#,
    )
    .bind(tenant.space_id)
    .bind(item_id)
    .bind(tenant.user_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(ScratchpadError::Missing)?;
    if item.member_user_id.is_none() {
        // Check inherited shared notes against the current bot mode.
        let bot = lock_bot(conn, tenant.space_id, &item.bot_id, true).await?;
        if bot.private && bot.creator != tenant.user_id && !is_owner {
            return Err(ScratchpadError::Locked);
        }
    }
    Ok(item)
}
